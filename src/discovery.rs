//! Discovery: similar tracks and artists, top tracks, recommendations and
//! generated playlists.
//!
//! The labs similarity datasets answer on their own host, so those requests
//! compose their URLs from the configured `labsBaseUrl` setting
//! ([`crate::url::DEFAULT_LABS_BASE_URL`] unless an administrator points it at a
//! labs mirror or a test double); everything else uses the configured API base
//! URL. The labs calls stay **unauthenticated**: the labs host is a public
//! dataset host, and sending the listener's token there would hand a credential
//! to a second origin for no benefit. Every translation is a pure function over
//! the decoded payloads, so the shapes are unit-tested on the host target.

use hearthsound_plugin::scrobble_discovery_link_provider::exports::hearthsound::plugin::discovery::{
    ArtistSeed, GeneratedPlaylist, PlaylistSummary, SuggestedArtist, SuggestedTrack, TrackSeed,
};
use hearthsound_plugin::types::{IdPair, ProviderError};

use crate::api::{Client, METADATA_BATCH};
use crate::lb;
use crate::time;
use crate::url;

/// Name of the request member that selects metadata portions.
const METADATA_INC: &str = "artist release";

/// Most recommendations one call may ask ListenBrainz for.
///
/// The endpoint publishes a per-request ceiling; the metadata lookups that name
/// the recommendations are batched separately.
const MAX_RECOMMENDATIONS: u32 = 100;

/// Most playlists read from a user before the plugin stops.
const MAX_PLAYLISTS: usize = 100;

/// Returns the first identifier of `ids` in the given namespace.
///
/// # Parameters
///
/// - `ids`: the identifiers to search.
/// - `namespace`: the namespace to match.
///
/// # Returns
///
/// The first matching value, or `None`.
fn id_value<'a>(ids: &'a [IdPair], namespace: &str) -> Option<&'a str> {
    ids.iter()
        .find(|id| id.namespace == namespace)
        .map(|id| id.value.as_str())
}

/// Builds an id pair.
///
/// # Parameters
///
/// - `namespace`: the identifier namespace.
/// - `value`: the identifier value.
///
/// # Returns
///
/// The pair.
fn pair(namespace: &str, value: &str) -> IdPair {
    IdPair {
        namespace: namespace.to_string(),
        value: value.to_string(),
    }
}

/// Builds the labs URL that asks for artists similar to a seed.
///
/// # Parameters
///
/// - `labs_base`: the configured labs base URL.
/// - `mbid`: the seed artist's MusicBrainz id.
///
/// # Returns
///
/// The absolute URL of the similarity endpoint, with the dataset name
/// percent-encoded so it cannot add a parameter.
pub(crate) fn similar_artists_url(labs_base: &str, mbid: &str) -> String {
    let path = format!(
        "similar-artists/json?artist_mbids={}&algorithm={}",
        url::encode_component(mbid),
        url::encode_component(url::SIMILAR_ARTISTS_ALGORITHM)
    );
    url::endpoint(labs_base, &path)
}

/// Builds the labs URL that asks for tracks similar to a seed.
///
/// # Parameters
///
/// - `labs_base`: the configured labs base URL.
/// - `mbid`: the seed track's MusicBrainz recording id.
///
/// # Returns
///
/// The absolute URL of the similarity endpoint, with the dataset name
/// percent-encoded so it cannot add a parameter.
pub(crate) fn similar_recordings_url(labs_base: &str, mbid: &str) -> String {
    let path = format!(
        "similar-recordings/json?recording_mbids={}&algorithm={}",
        url::encode_component(mbid),
        url::encode_component(url::SIMILAR_RECORDINGS_ALGORITHM)
    );
    url::endpoint(labs_base, &path)
}

/// Builds the labs URL that looks up a recording's canonical MusicBrainz id.
///
/// # Parameters
///
/// - `labs_base`: the configured labs base URL.
/// - `artist`: the artist credit name.
/// - `title`: the cleaned recording title.
///
/// # Returns
///
/// The absolute URL of the ACR lookup endpoint, with both parameters
/// percent-encoded.
pub(crate) fn acr_lookup_url(labs_base: &str, artist: &str, title: &str) -> String {
    let path = format!(
        "acr-lookup/json?artist_credit_name={}&recording_name={}",
        url::encode_component(artist),
        url::encode_component(title)
    );
    url::endpoint(labs_base, &path)
}

/// Removes featured-artist and edition details from a title.
///
/// The labs lookup matches titles strictly, so `Numb (Remastered)` and
/// `Money Trees (feat. Jay Rock)` are folded to `Numb` and `Money Trees`
/// before the lookup. Brackets that name a featured artist or an edition, a
/// trailing edition segment after a dash, and a trailing featured-artist credit
/// are dropped.
///
/// # Parameters
///
/// - `text`: the track title.
///
/// # Returns
///
/// The trimmed title without featured or edition details.
fn clean_title(text: &str) -> String {
    let mut stripped = String::with_capacity(text.len());
    let mut chars = text.char_indices().peekable();
    while let Some((_, ch)) = chars.next() {
        let close = match ch {
            '(' => Some(')'),
            '[' => Some(']'),
            _ => None,
        };
        if let Some(close) = close {
            let content_start = chars.peek().map_or(text.len(), |(index, _)| *index);
            if let Some(offset) = text[content_start..].find(close) {
                let end = content_start + offset;
                if is_ignorable_bracket(&text[content_start..end]) {
                    while let Some(&(_, next)) = chars.peek() {
                        chars.next();
                        if next == close {
                            break;
                        }
                    }
                    continue;
                }
            }
        }
        stripped.push(ch);
    }
    if let Some(position) = stripped.rfind(" - ")
        && contains_edition_word(&stripped[position + 3..])
    {
        stripped.truncate(position);
    }
    let lower = stripped.to_ascii_lowercase();
    let mut cut: Option<usize> = None;
    for marker in [" featuring ", " feat. ", " feat ", " ft. ", " ft "] {
        if let Some(position) = lower.find(marker) {
            cut = Some(cut.map_or(position, |current| current.min(position)));
        }
    }
    if let Some(position) = cut {
        stripped.truncate(position);
    }
    stripped.trim().to_owned()
}

/// Reports whether bracket content names a featured artist or an edition.
fn is_ignorable_bracket(content: &str) -> bool {
    starts_with_credit_word(content) || contains_edition_word(content)
}

/// Reports whether text starts with a featured-artist word.
fn starts_with_credit_word(content: &str) -> bool {
    let lower = content.trim().to_ascii_lowercase();
    for word in ["featuring", "feat", "ft", "with"] {
        if let Some(rest) = lower.strip_prefix(word)
            && (rest.is_empty() || rest.starts_with([' ', '.', ',', ':', ';', '-', '(', '[']))
        {
            return true;
        }
    }
    false
}

/// Reports whether text names an edition.
fn contains_edition_word(text: &str) -> bool {
    let folded = text.to_ascii_lowercase();
    [
        "remaster",
        "deluxe",
        "edition",
        "anniversary",
        "mono",
        "stereo",
        "expanded",
        "bonus",
    ]
    .iter()
    .any(|word| folded.contains(word))
}

/// Asks the labs similarity dataset for artists similar to a seed.
///
/// # Parameters
///
/// - `labs_base`: the configured labs base URL.
/// - `seed`: the seed artist.
/// - `limit`: maximum number of artists to return.
///
/// # Returns
///
/// The similar artists in the dataset's order. An empty list means the seed
/// carries no MusicBrainz artist id or the dataset knows nothing similar.
///
/// # Errors
///
/// Returns the provider error of the request.
pub(crate) fn similar_artists(
    labs_base: &str,
    seed: &ArtistSeed,
    limit: u32,
) -> Result<Vec<SuggestedArtist>, ProviderError> {
    let Some(mbid) = id_value(&seed.ids, "mb-artist") else {
        return Ok(Vec::new());
    };

    let rows: Vec<lb::SimilarArtist> =
        crate::api::get_absolute(&similar_artists_url(labs_base, mbid))?;

    Ok(suggested_artists(&rows, limit))
}

/// Asks the labs similarity dataset for tracks similar to a seed.
///
/// The dataset answers only for one canonical recording id per song, so the
/// seed's title and first artist are first looked up through the anonymous ACR
/// lookup to find that id. When the lookup has no id or the dataset answers no
/// rows, the seed's own `mb-recording` id is tried when it differs.
///
/// # Parameters
///
/// - `labs_base`: the configured labs base URL.
/// - `seed`: the seed track.
/// - `limit`: maximum number of tracks to return.
///
/// # Returns
///
/// The similar tracks in the dataset's order. An empty list means no id could
/// be resolved or the dataset knows nothing similar.
///
/// # Errors
///
/// Returns the provider error of the request.
pub(crate) fn similar_tracks(
    labs_base: &str,
    seed: &TrackSeed,
    limit: u32,
) -> Result<Vec<SuggestedTrack>, ProviderError> {
    let own_mbid = id_value(&seed.ids, "mb-recording").map(str::to_owned);
    let artist = seed.artists.first().map(String::as_str).unwrap_or("");
    let title = clean_title(&seed.title);
    let mut canonical: Option<String> = None;
    if !artist.is_empty() && !title.is_empty() {
        let rows: Vec<lb::AcrLookup> =
            crate::api::get_absolute(&acr_lookup_url(labs_base, artist, &title))?;
        canonical = rows
            .into_iter()
            .find_map(|row| row.recording_mbid.filter(|value| !value.is_empty()));
    }
    if let Some(mbid) = canonical.as_deref() {
        let rows: Vec<lb::SimilarRecording> =
            crate::api::get_absolute(&similar_recordings_url(labs_base, mbid))?;
        let tracks = suggested_tracks_from_similar(&rows, limit);
        if !tracks.is_empty() {
            return Ok(tracks);
        }
    }
    let Some(own) = own_mbid else {
        return Ok(Vec::new());
    };
    if canonical.as_deref() == Some(own.as_str()) {
        return Ok(Vec::new());
    }
    let rows: Vec<lb::SimilarRecording> =
        crate::api::get_absolute(&similar_recordings_url(labs_base, &own))?;
    Ok(suggested_tracks_from_similar(&rows, limit))
}

/// Asks ListenBrainz for an artist's most listened recordings.
///
/// The popularity endpoint is not public: ListenBrainz answers every anonymous
/// request with `401` and a message saying an auth token is needed. Without a
/// linked account there is no token, so this answers nothing and sends no
/// request at all - a question that can only be refused is not worth the round
/// trip, and the catalog layer's other instances answer the top-songs shelf
/// instead.
///
/// # Parameters
///
/// - `client`: the API client, carrying the listener's token.
/// - `seed`: the seed artist.
/// - `limit`: maximum number of tracks to return.
///
/// # Returns
///
/// The artist's top recordings by listen count. An empty list means the seed
/// carries no MusicBrainz artist id, or the caller has no token.
///
/// # Errors
///
/// Returns the provider error of the request.
pub(crate) fn artist_top_tracks(
    client: &Client<'_>,
    seed: &ArtistSeed,
    limit: u32,
) -> Result<Vec<SuggestedTrack>, ProviderError> {
    let Some(mbid) = id_value(&seed.ids, "mb-artist") else {
        return Ok(Vec::new());
    };

    if client.token.is_none() {
        return Ok(Vec::new());
    }

    let rows: Vec<lb::PopularRecording> = client.get(&format!(
        "1/popularity/top-recordings-for-artist/{}",
        url::encode_component(mbid)
    ))?;

    Ok(suggested_tracks_from_popular(&rows, limit))
}

/// Builds the API path that asks for recordings tagged with a genre.
///
/// # Parameters
///
/// - `genre`: the lowercase genre or tag name.
/// - `count`: most rows to ask for.
///
/// # Returns
///
/// The path relative to the API base URL.
pub(crate) fn tag_recordings_path(genre: &str, count: u32) -> String {
    format!(
        "1/lb-radio/tags?tag={}&operator=or&pop_begin=0&pop_end=100&count={count}",
        url::encode_component(genre)
    )
}

/// Ranks tag rows by tag count and keeps the rows that name a recording.
///
/// # Parameters
///
/// - `rows`: the tag endpoint rows.
/// - `limit`: maximum number of rows.
///
/// # Returns
///
/// One recommendation per row, highest `tag_count` first with ties in the
/// endpoint's order, duplicate recording ids removed, truncated to `limit`.
pub(crate) fn ranked_tag_recordings(rows: &[lb::TagRecording], limit: u32) -> Vec<lb::ScoredMbid> {
    let mut ranked: Vec<(&str, u32)> = rows
        .iter()
        .filter_map(|row| {
            let mbid = row
                .recording_mbid
                .as_deref()
                .filter(|mbid| !mbid.is_empty())?;
            Some((mbid, row.tag_count.unwrap_or(0)))
        })
        .collect();
    ranked.sort_by_key(|row| std::cmp::Reverse(row.1));

    let mut seen = std::collections::HashSet::new();
    ranked
        .into_iter()
        .filter(|(mbid, _)| seen.insert(*mbid))
        .take(limit as usize)
        .map(|(mbid, _)| lb::ScoredMbid {
            recording_mbid: mbid.to_string(),
            score: None,
        })
        .collect()
}

/// Fetches metadata for a list of recording ids in batches.
///
/// # Parameters
///
/// - `client`: the API client.
/// - `mbids`: the recording ids.
///
/// # Returns
///
/// The merged metadata answer.
///
/// # Errors
///
/// Returns the provider error of the first failed lookup.
fn recording_metadata(client: &Client<'_>, mbids: &[&str]) -> Result<lb::Metadata, ProviderError> {
    let mut metadata = lb::Metadata::new();
    for batch in mbids.chunks(METADATA_BATCH) {
        let body = serde_json::json!({
            "recording_mbids": batch,
            "inc": METADATA_INC,
        });
        let part: lb::Metadata = client.post("1/metadata/recording/", &body)?;
        metadata.extend(part);
    }
    Ok(metadata)
}

/// Asks ListenBrainz for recordings most tagged with a genre.
///
/// # Parameters
///
/// - `client`: the API client; no token is needed.
/// - `genre`: the lowercase genre or tag name.
/// - `limit`: maximum number of tracks to return.
///
/// # Returns
///
/// Suggested tracks ordered by tag count descending, named from the recording
/// metadata. Rows without metadata or an artist credit are dropped.
///
/// # Errors
///
/// Returns the provider error of a failed request.
pub(crate) fn genre_top_tracks(
    client: &Client<'_>,
    genre: &str,
    limit: u32,
) -> Result<Vec<SuggestedTrack>, ProviderError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let count = limit.min(MAX_RECOMMENDATIONS);
    let rows: Vec<lb::TagRecording> = client.get(&tag_recordings_path(genre, count))?;
    let ranked = ranked_tag_recordings(&rows, count);
    let mbids: Vec<&str> = ranked
        .iter()
        .map(|row| row.recording_mbid.as_str())
        .collect();
    let metadata = recording_metadata(client, &mbids)?;

    Ok(suggested_tracks_from_metadata(&ranked, &metadata, limit))
}

/// Asks ListenBrainz for artists most tagged with a genre.
///
/// # Parameters
///
/// - `client`: the API client; no token is needed.
/// - `genre`: the lowercase genre or tag name.
/// - `limit`: maximum number of artists to return.
///
/// # Returns
///
/// Distinct credited artists in order of first appearance across the ranked
/// recordings, truncated to `limit`.
///
/// # Errors
///
/// Returns the provider error of a failed request.
pub(crate) fn genre_top_artists(
    client: &Client<'_>,
    genre: &str,
    limit: u32,
) -> Result<Vec<SuggestedArtist>, ProviderError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let rows: Vec<lb::TagRecording> =
        client.get(&tag_recordings_path(genre, MAX_RECOMMENDATIONS))?;
    let ranked = ranked_tag_recordings(&rows, MAX_RECOMMENDATIONS);
    let mbids: Vec<&str> = ranked
        .iter()
        .map(|row| row.recording_mbid.as_str())
        .collect();
    let metadata = recording_metadata(client, &mbids)?;

    Ok(suggested_artists_from_metadata(&ranked, &metadata, limit))
}

/// Reads the user's collaborative-filtering recommendations, with names.
///
/// # Parameters
///
/// - `client`: the API client, carrying the listener's token.
/// - `user_name`: the listener's ListenBrainz name.
/// - `limit`: maximum number of tracks to return.
///
/// # Returns
///
/// The recommended tracks in recommendation order. Recommendations without
/// metadata on ListenBrainz are dropped because a suggestion without a title
/// cannot be resolved.
///
/// # Errors
///
/// Returns the provider error of the request.
pub(crate) fn recommended_tracks(
    client: &Client<'_>,
    user_name: &str,
    limit: u32,
) -> Result<Vec<SuggestedTrack>, ProviderError> {
    let count = limit.clamp(1, MAX_RECOMMENDATIONS);
    let path = format!(
        "1/cf/recommendation/user/{}/recording?count={count}",
        url::encode_component(user_name)
    );

    let Some(answer) = client.get_optional::<lb::Recommendation>(&path)? else {
        return Ok(Vec::new());
    };

    let mbids: Vec<&str> = answer
        .payload
        .mbids
        .iter()
        .map(|row| row.recording_mbid.as_str())
        .collect();
    let metadata = recording_metadata(client, &mbids)?;

    Ok(suggested_tracks_from_metadata(
        &answer.payload.mbids,
        &metadata,
        limit,
    ))
}

/// Reads the playlists ListenBrainz generated for a user.
///
/// # Parameters
///
/// - `client`: the API client.
/// - `user_name`: the listener's ListenBrainz name.
///
/// # Returns
///
/// One generated playlist per created-for playlist, with its tracks read from
/// the playlist document. A playlist without a title or an identifier is
/// skipped.
///
/// # Errors
///
/// Returns the provider error of a request.
pub(crate) fn playlists(
    client: &Client<'_>,
    user_name: &str,
) -> Result<Vec<GeneratedPlaylist>, ProviderError> {
    let path = format!(
        "1/user/{}/playlists/createdfor?count={MAX_PLAYLISTS}",
        url::encode_component(user_name)
    );
    let created: lb::CreatedFor = client.get(&path)?;

    let mut playlists = Vec::new();
    for entry in created.playlists {
        let Some(summary) = playlist_summary(&entry.playlist) else {
            continue;
        };
        let Some(identifier) = entry.playlist.identifier.as_deref() else {
            continue;
        };
        let Some(mbid) = mbid_from_identifier(identifier) else {
            continue;
        };

        let document: lb::JspfDocument =
            client.get(&format!("1/playlist/{}", url::encode_component(mbid)))?;
        playlists.push(GeneratedPlaylist {
            summary,
            tracks: jspf_tracks(&document.playlist),
        });
    }

    Ok(playlists)
}

/// Maps labs similarity rows to suggested artists.
///
/// # Parameters
///
/// - `rows`: the rows the dataset answered.
/// - `limit`: maximum number of artists.
///
/// # Returns
///
/// One suggestion per row that names an artist and an artist id, truncated to
/// `limit`.
pub(crate) fn suggested_artists(rows: &[lb::SimilarArtist], limit: u32) -> Vec<SuggestedArtist> {
    rows.iter()
        .filter_map(|row| {
            let name = row.name.as_deref().filter(|name| !name.is_empty())?;
            let mbid = row.artist_mbid.as_deref()?;
            Some(SuggestedArtist {
                name: name.to_string(),
                ids: vec![pair("mb-artist", mbid)],
                score: row.score.map(|score| score as f32),
            })
        })
        .take(limit as usize)
        .collect()
}

/// Maps labs similarity rows to suggested tracks.
///
/// # Parameters
///
/// - `rows`: the rows the dataset answered.
/// - `limit`: maximum number of tracks.
///
/// # Returns
///
/// One suggestion per row that carries a title, a recording id and an artist
/// credit, truncated to `limit`.
pub(crate) fn suggested_tracks_from_similar(
    rows: &[lb::SimilarRecording],
    limit: u32,
) -> Vec<SuggestedTrack> {
    rows.iter()
        .filter_map(|row| {
            let title = row.recording_name.as_deref()?;
            let mbid = row.recording_mbid.as_deref()?;
            let artist = row
                .artist_credit_name
                .as_deref()
                .filter(|name| !name.is_empty())?;

            let mut ids = vec![pair("mb-recording", mbid)];
            for artist_mbid in row.artist_credit_mbids.iter().flatten() {
                ids.push(pair("mb-artist", artist_mbid));
            }

            Some(SuggestedTrack {
                title: title.to_string(),
                artists: vec![artist.to_string()],
                album: row.release_name.clone(),
                duration_ms: None,
                ids,
                score: row.score.map(|score| score as f32),
            })
        })
        .take(limit as usize)
        .collect()
}

/// Maps popularity rows to suggested tracks.
///
/// # Parameters
///
/// - `rows`: the rows the popularity endpoint answered.
/// - `limit`: maximum number of tracks.
///
/// # Returns
///
/// One suggestion per row that carries a title, a recording id and an artist,
/// truncated to `limit`.
pub(crate) fn suggested_tracks_from_popular(
    rows: &[lb::PopularRecording],
    limit: u32,
) -> Vec<SuggestedTrack> {
    rows.iter()
        .filter_map(|row| {
            let title = row.recording_name.as_deref()?;
            let mbid = row.recording_mbid.as_deref()?;
            let artist = row.artist_name.as_deref().filter(|name| !name.is_empty())?;
            Some(SuggestedTrack {
                title: title.to_string(),
                artists: vec![artist.to_string()],
                album: row.release_name.clone(),
                duration_ms: row.length,
                ids: vec![pair("mb-recording", mbid)],
                score: None,
            })
        })
        .take(limit as usize)
        .collect()
}

/// Joins recommendations with the metadata fetched for them.
///
/// # Parameters
///
/// - `recommendations`: the recommended recordings, best first.
/// - `metadata`: the metadata lookup answer, keyed by recording mbid.
/// - `limit`: maximum number of tracks.
///
/// # Returns
///
/// One suggestion per recommendation that has a title and an artist credit,
/// keeping the recommendation order and its score. The credited artist names
/// become the artist list, and each credited MusicBrainz id becomes an
/// `mb-artist` pair.
pub(crate) fn suggested_tracks_from_metadata(
    recommendations: &[lb::ScoredMbid],
    metadata: &lb::Metadata,
    limit: u32,
) -> Vec<SuggestedTrack> {
    recommendations
        .iter()
        .filter_map(|recommendation| {
            let entry = metadata.get(&recommendation.recording_mbid)?;
            let recording = entry.recording.as_ref()?;
            let title = recording.name.as_deref()?;

            let mut artists = Vec::new();
            let mut ids = vec![pair("mb-recording", &recommendation.recording_mbid)];

            if let Some(artist) = entry.artist.as_ref() {
                for credited in &artist.artists {
                    if let Some(name) = credited.name.as_deref().filter(|name| !name.is_empty()) {
                        artists.push(name.to_string());
                    }
                    if let Some(mbid) = credited.artist_mbid.as_deref() {
                        ids.push(pair("mb-artist", mbid));
                    }
                }
                if artists.is_empty()
                    && let Some(name) = artist.name.as_deref().filter(|name| !name.is_empty())
                {
                    artists.push(name.to_string());
                }
            }

            if artists.is_empty() {
                return None;
            }

            Some(SuggestedTrack {
                title: title.to_string(),
                artists,
                album: entry
                    .release
                    .as_ref()
                    .and_then(|release| release.name.clone()),
                duration_ms: recording.length,
                ids,
                score: recommendation.score.map(|score| score as f32),
            })
        })
        .take(limit as usize)
        .collect()
}

/// Collects distinct artists from the metadata of ranked recordings.
///
/// # Parameters
///
/// - `recordings`: recording ids in rank order.
/// - `metadata`: the metadata lookup answer, keyed by recording mbid.
/// - `limit`: maximum number of artists.
///
/// # Returns
///
/// Distinct credited artists in order of first appearance, each carrying its
/// MusicBrainz artist id, truncated to `limit`. Artists without an id or name
/// are skipped.
pub(crate) fn suggested_artists_from_metadata(
    recordings: &[lb::ScoredMbid],
    metadata: &lb::Metadata,
    limit: u32,
) -> Vec<SuggestedArtist> {
    let mut seen = std::collections::HashSet::new();
    let mut artists = Vec::new();
    for recording in recordings {
        if artists.len() >= limit as usize {
            break;
        }
        let Some(entry) = metadata.get(&recording.recording_mbid) else {
            continue;
        };
        let Some(credit) = entry.artist.as_ref() else {
            continue;
        };
        for credited in &credit.artists {
            let Some(name) = credited.name.as_deref().filter(|name| !name.is_empty()) else {
                continue;
            };
            let Some(mbid) = credited
                .artist_mbid
                .as_deref()
                .filter(|mbid| !mbid.is_empty())
            else {
                continue;
            };
            if !seen.insert(mbid) {
                continue;
            }
            artists.push(SuggestedArtist {
                name: name.to_string(),
                ids: vec![pair("mb-artist", mbid)],
                score: None,
            });
            if artists.len() >= limit as usize {
                break;
            }
        }
    }
    artists
}

/// Derives the stable reference of a generated playlist.
///
/// # Parameters
///
/// - `playlist`: the playlist metadata.
///
/// # Returns
///
/// The generator name ListenBrainz records for the playlist slot (for example
/// `weekly-jams`), which stays the same across refreshes; the playlist's
/// identifier is used when the generator did not name itself, which keeps a
/// hand-written or third-party playlist addressable too.
fn playlist_reference(playlist: &lb::PlaylistMetadata) -> Option<String> {
    let generator = playlist
        .extension
        .as_ref()
        .and_then(|extension| extension.playlist.as_ref())
        .and_then(|body| body.additional_metadata.as_ref())
        .and_then(|metadata| metadata.algorithm_metadata.as_ref())
        .and_then(|algorithm| algorithm.source_patch.as_deref())
        .filter(|patch| !patch.is_empty());

    if let Some(patch) = generator {
        return Some(patch.to_string());
    }

    let identifier = playlist.identifier.as_deref()?;
    mbid_from_identifier(identifier).map(str::to_string)
}

/// Returns when a generated playlist retires.
///
/// # Parameters
///
/// - `playlist`: the playlist metadata.
///
/// # Returns
///
/// The expiry in unix milliseconds, when the generator records one.
fn playlist_expiry(playlist: &lb::PlaylistMetadata) -> Option<u64> {
    let value = playlist
        .extension
        .as_ref()
        .and_then(|extension| extension.playlist.as_ref())
        .and_then(|body| body.additional_metadata.as_ref())
        .and_then(|metadata| metadata.expires_at.as_deref())?;

    time::parse_iso8601_ms(value)
}

/// Builds the summary of a generated playlist.
///
/// # Parameters
///
/// - `playlist`: the playlist metadata.
///
/// # Returns
///
/// The summary, or `None` when the playlist has no title or no stable
/// reference.
pub(crate) fn playlist_summary(playlist: &lb::PlaylistMetadata) -> Option<PlaylistSummary> {
    Some(PlaylistSummary {
        reference: playlist_reference(playlist)?,
        name: playlist.title.clone()?,
        description: playlist.annotation.clone(),
        expires_at: playlist_expiry(playlist),
    })
}

/// Maps the tracks of a JSPF playlist.
///
/// # Parameters
///
/// - `playlist`: the playlist document.
///
/// # Returns
///
/// One suggestion per track in playlist order. A track without a title, an
/// artist credit and a recording identifier is dropped: the server resolves
/// suggestions by recording id, and the rest cannot identify it.
pub(crate) fn jspf_tracks(playlist: &lb::JspfPlaylist) -> Vec<SuggestedTrack> {
    playlist
        .track
        .iter()
        .filter_map(|track| {
            let title = track.title.as_deref()?;
            let identifiers = track.identifier.clone();
            let mbid = identifiers.iter().find_map(|uri| recording_mbid(uri))?;

            let mut ids = vec![pair("mb-recording", mbid)];
            let mut artists = Vec::new();

            if let Some(additional) = track
                .extension
                .as_ref()
                .and_then(|extension| extension.track.as_ref())
                .and_then(|body| body.additional_metadata.as_ref())
            {
                for credited in &additional.artists {
                    if let Some(name) = credited
                        .artist_credit_name
                        .as_deref()
                        .filter(|name| !name.is_empty())
                    {
                        artists.push(name.to_string());
                    }
                    if let Some(artist_mbid) = credited.artist_mbid.as_deref() {
                        ids.push(pair("mb-artist", artist_mbid));
                    }
                }
            }

            if artists.is_empty()
                && let Some(creator) = track.creator.as_deref().filter(|name| !name.is_empty())
            {
                artists.push(creator.to_string());
            }

            if artists.is_empty() {
                return None;
            }

            Some(SuggestedTrack {
                title: title.to_string(),
                artists,
                album: track.album.clone(),
                duration_ms: track.duration,
                ids,
                score: None,
            })
        })
        .collect()
}

/// Returns the recording id at the end of a MusicBrainz recording URI.
///
/// # Parameters
///
/// - `uri`: the identifier element of a JSPF track.
///
/// # Returns
///
/// The id that follows `/recording/`, without a query or fragment, or `None`
/// for a URI that does not name a recording.
pub(crate) fn recording_mbid(uri: &str) -> Option<&str> {
    let path = uri.split(['?', '#']).next().unwrap_or(uri);
    let index = path.rfind("/recording/")?;
    let mbid = &path[index + "/recording/".len()..];
    (!mbid.is_empty()).then_some(mbid)
}

/// Returns the last path segment of a playlist identifier.
///
/// # Parameters
///
/// - `identifier`: the playlist's canonical URL.
///
/// # Returns
///
/// The identifier's last non-empty segment, or `None` for a URL without one.
pub(crate) fn mbid_from_identifier(identifier: &str) -> Option<&str> {
    let path = identifier.split(['?', '#']).next().unwrap_or(identifier);
    let segment = path.trim_end_matches('/').rsplit('/').next()?;
    (!segment.is_empty()).then_some(segment)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parses one embedded fixture.
    fn fixture<T: serde::de::DeserializeOwned>(name: &str) -> T {
        let text = match name {
            "similar_artists" => include_str!("fixtures/similar_artists.json"),
            "similar_recordings" => include_str!("fixtures/similar_recordings.json"),
            "top_recordings" => include_str!("fixtures/top_recordings.json"),
            "recommendation" => include_str!("fixtures/recommendation.json"),
            "metadata_recording" => include_str!("fixtures/metadata_recording.json"),
            "metadata_tag" => include_str!("fixtures/metadata_tag.json"),
            "tag_recordings" => include_str!("fixtures/tag_recordings.json"),
            "createdfor" => include_str!("fixtures/createdfor.json"),
            "playlist" => include_str!("fixtures/playlist.json"),
            other => panic!("unknown fixture {other}"),
        };
        serde_json::from_str(text).unwrap()
    }

    /// A client that is never asked to send anything.
    fn unqueried_client() -> Client<'static> {
        Client {
            base_url: "https://api.listenbrainz.org",
            token: None,
        }
    }

    #[test]
    fn a_seed_without_ids_answers_nothing_for_artists_and_popularity() {
        let client = unqueried_client();
        let artist = ArtistSeed {
            name: "Radiohead".to_string(),
            ids: Vec::new(),
        };

        assert!(
            similar_artists("https://labs.example.test", &artist, 10)
                .unwrap()
                .is_empty()
        );
        assert!(artist_top_tracks(&client, &artist, 10).unwrap().is_empty());
    }

    #[test]
    fn a_track_without_artist_or_title_answers_nothing() {
        let track = TrackSeed {
            title: String::new(),
            artists: Vec::new(),
            ids: Vec::new(),
        };

        assert!(
            similar_tracks("https://labs.example.test", &track, 10)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn acr_lookup_reads_the_canonical_recording_id() {
        let rows: Vec<lb::AcrLookup> =
            serde_json::from_str(r#"[{"recording_mbid":"2d06f1ff-41e5-4e53-913a-c670b99c9d1e"}]"#)
                .unwrap();

        assert_eq!(
            rows[0].recording_mbid.as_deref(),
            Some("2d06f1ff-41e5-4e53-913a-c670b99c9d1e")
        );
    }

    #[test]
    fn titles_are_cleaned_before_the_lookup() {
        assert_eq!(clean_title("Numb (Remastered)"), "Numb");
        assert_eq!(clean_title("Money Trees (feat. Jay Rock)"), "Money Trees");
        assert_eq!(clean_title("Money Trees feat. Jay Rock"), "Money Trees");
        assert_eq!(
            clean_title("Come Together - Remastered 2009"),
            "Come Together"
        );
        assert_eq!(clean_title("Song (Live)"), "Song (Live)");
    }

    #[test]
    fn the_acr_lookup_url_encodes_artist_and_title() {
        assert_eq!(
            acr_lookup_url("https://labs.example.test/", "Yeah Yeah Yeahs", "Maps"),
            "https://labs.example.test/acr-lookup/json?artist_credit_name=Yeah%20Yeah%20Yeahs&recording_name=Maps"
        );
    }

    #[test]
    fn a_listener_without_a_token_is_not_asked() {
        let artist = ArtistSeed {
            name: "Radiohead".to_string(),
            ids: vec![hearthsound_plugin::types::IdPair {
                namespace: "mb-artist".to_string(),
                value: "a74b1b7f-71a5-4011-9441-d0b5e4122711".to_string(),
            }],
        };

        // A client with no token would reach the host's `host-http` import and
        // fail there; answering nothing proves no request was made.
        assert!(
            artist_top_tracks(&unqueried_client(), &artist, 10)
                .unwrap()
                .is_empty(),
            "the popularity endpoint needs a token, so no request is sent without one"
        );
    }

    #[test]
    fn the_labs_urls_use_the_configured_labs_base() {
        assert_eq!(
            similar_artists_url("https://labs.example.test/", "artist-id"),
            format!(
                "https://labs.example.test/similar-artists/json?artist_mbids=artist-id&algorithm={}",
                url::SIMILAR_ARTISTS_ALGORITHM
            )
        );
        assert_eq!(
            similar_recordings_url("https://labs.example.test", "recording-id"),
            format!(
                "https://labs.example.test/similar-recordings/json?recording_mbids=recording-id&algorithm={}",
                url::SIMILAR_RECORDINGS_ALGORITHM
            )
        );
    }

    #[test]
    fn the_labs_request_carries_no_credential() {
        let url = similar_artists_url("https://labs.example.test", "artist-id");
        let request = crate::api::absolute_request(&url);

        assert_eq!(request.method, "GET");
        assert_eq!(request.url, url);
        assert!(
            request
                .headers
                .iter()
                .all(|(name, _)| !name.eq_ignore_ascii_case("authorization")),
            "a labs request must not carry the listener's token: {:?}",
            request.headers
        );
    }

    #[test]
    fn similar_artists_keep_the_dataset_order_and_score() {
        let rows: Vec<lb::SimilarArtist> = fixture("similar_artists");
        let artists = suggested_artists(&rows, 1);

        assert_eq!(artists.len(), 1);
        assert_eq!(artists[0].name, "Nirvana");
        assert_eq!(artists[0].ids[0].namespace, "mb-artist");
        assert_eq!(
            artists[0].ids[0].value,
            "5b11f4ce-a62d-471e-81fc-a69a8278c7da"
        );
        assert_eq!(artists[0].score, Some(11_156.0));
    }

    #[test]
    fn similar_tracks_carry_the_recording_and_artist_ids() {
        let rows: Vec<lb::SimilarRecording> = fixture("similar_recordings");
        let tracks = suggested_tracks_from_similar(&rows, 10);

        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].title, "Familiar");
        assert_eq!(tracks[0].artists, vec!["Nils Frahm".to_string()]);
        assert_eq!(tracks[0].album.as_deref(), Some("Felt"));
        assert_eq!(
            tracks[0]
                .ids
                .iter()
                .map(|id| (id.namespace.as_str(), id.value.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("mb-recording", "31dad9e2-25fc-48aa-8c01-72c3729f53a1"),
                ("mb-artist", "d03a54bc-6e07-4c04-a8d4-7fbf2bd07a01"),
            ]
        );
    }

    #[test]
    fn top_tracks_read_the_duration_and_drop_untitled_rows() {
        let rows: Vec<lb::PopularRecording> = fixture("top_recordings");
        let tracks = suggested_tracks_from_popular(&rows, 10);

        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].title, "Closer");
        assert_eq!(tracks[0].artists, vec!["Nine Inch Nails".to_string()]);
        assert_eq!(tracks[0].duration_ms, Some(373_133));
        assert_eq!(tracks[1].title, "Hurt");
    }

    #[test]
    fn recommendations_take_their_names_from_the_metadata() {
        let answer: lb::Recommendation = fixture("recommendation");
        let metadata: lb::Metadata = fixture("metadata_recording");

        let tracks = suggested_tracks_from_metadata(&answer.payload.mbids, &metadata, 10);

        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].title, "Nothing");
        assert_eq!(
            tracks[0].artists,
            vec!["Christian Loffler".to_string(), "Adna".to_string()]
        );
        assert_eq!(tracks[0].album.as_deref(), Some("Felt"));
        assert_eq!(tracks[0].duration_ms, Some(178_800));
        assert_eq!(tracks[0].score, Some(9.345));
        assert_eq!(
            tracks[0]
                .ids
                .iter()
                .map(|id| id.value.as_str())
                .collect::<Vec<_>>(),
            vec![
                "3c525387-0f7e-47e4-a731-64ce87819717",
                "a0d91c38-f5dc-487b-9b30-b67de1e7489e",
                "69cc0c33-a4d9-4f48-bcd6-010eddee5fcb",
            ]
        );
    }

    #[test]
    fn recommendations_without_metadata_are_dropped() {
        let answer: lb::Recommendation = fixture("recommendation");
        let metadata = lb::Metadata::new();
        assert!(suggested_tracks_from_metadata(&answer.payload.mbids, &metadata, 10).is_empty());
    }

    #[test]
    fn the_playlist_reference_is_the_created_for_source_patch() {
        let answer: lb::CreatedFor = fixture("createdfor");
        let summary = playlist_summary(&answer.playlists[0].playlist).unwrap();

        assert_eq!(summary.reference, "weekly-jams");
        assert_eq!(summary.name, "Weekly Jams for rob");
        assert_eq!(summary.description.as_deref(), Some("A weekly playlist."));
        assert_eq!(summary.expires_at, Some(1_793_916_318_572));
    }

    #[test]
    fn the_playlist_reference_falls_back_to_the_identifier() {
        let mut playlist: lb::PlaylistMetadata = fixture::<lb::CreatedFor>("createdfor")
            .playlists
            .remove(0)
            .playlist;
        playlist.identifier = Some(
            "https://listenbrainz.org/playlist/6f1b1c0c-2aee-415e-933a-4f9b1c2d0c29".to_string(),
        );
        playlist.extension = None;

        let summary = playlist_summary(&playlist).unwrap();
        assert_eq!(summary.reference, "6f1b1c0c-2aee-415e-933a-4f9b1c2d0c29");
        assert_eq!(summary.expires_at, None);
    }

    #[test]
    fn jspf_tracks_carry_the_credit_and_the_recording_id() {
        let document: lb::JspfDocument = fixture("playlist");
        let tracks = jspf_tracks(&document.playlist);

        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].title, "Nothing");
        assert_eq!(
            tracks[0].artists,
            vec!["Christian Loffler".to_string(), "Adna".to_string()]
        );
        assert_eq!(tracks[0].album.as_deref(), Some("Felt"));
        assert_eq!(tracks[0].duration_ms, Some(178_800));
        assert_eq!(
            tracks[0].ids[0].value,
            "3c525387-0f7e-47e4-a731-64ce87819717"
        );
        assert_eq!(tracks[1].artists, vec!["Nils Frahm".to_string()]);
    }

    #[test]
    fn the_tag_url_asks_for_ranked_recordings_in_the_requested_genre() {
        assert_eq!(
            url::endpoint(
                "https://api.listenbrainz.org",
                &tag_recordings_path("r&b", 25)
            ),
            "https://api.listenbrainz.org/1/lb-radio/tags?tag=r%26b&operator=or&pop_begin=0&pop_end=100&count=25"
        );
    }

    #[test]
    fn tag_recordings_rank_by_tag_count_and_drop_missing_or_duplicate_ids() {
        let rows: Vec<lb::TagRecording> = fixture("tag_recordings");
        let ranked = ranked_tag_recordings(&rows, 10);

        assert_eq!(
            ranked
                .iter()
                .map(|row| row.recording_mbid.as_str())
                .collect::<Vec<_>>(),
            vec![
                "11111111-1111-4111-8111-111111111111",
                "33333333-3333-4333-8333-333333333333",
                "22222222-2222-4222-8222-222222222222",
            ]
        );
        assert_eq!(ranked_tag_recordings(&rows, 2).len(), 2);
    }

    #[test]
    fn genre_top_tracks_follow_tag_count_order_and_metadata() {
        let rows: Vec<lb::TagRecording> = fixture("tag_recordings");
        let ranked = ranked_tag_recordings(&rows, 10);
        let metadata: lb::Metadata = fixture("metadata_tag");
        let tracks = suggested_tracks_from_metadata(&ranked, &metadata, 10);

        assert_eq!(
            tracks
                .iter()
                .map(|track| track.title.as_str())
                .collect::<Vec<_>>(),
            vec!["Alpha", "Gamma", "Beta"]
        );
        assert_eq!(tracks[0].artists, vec!["Artist One", "Artist Two"]);
        assert_eq!(tracks[0].album.as_deref(), Some("Album A"));
        assert_eq!(tracks[0].score, None);
        assert_eq!(tracks[0].ids[0].namespace, "mb-recording");
        assert_eq!(
            tracks[0].ids[0].value,
            "11111111-1111-4111-8111-111111111111"
        );
    }

    #[test]
    fn genre_top_artists_are_distinct_in_order_of_first_appearance() {
        let rows: Vec<lb::TagRecording> = fixture("tag_recordings");
        let ranked = ranked_tag_recordings(&rows, 10);
        let metadata: lb::Metadata = fixture("metadata_tag");
        let artists = suggested_artists_from_metadata(&ranked, &metadata, 10);

        assert_eq!(
            artists
                .iter()
                .map(|artist| artist.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Artist One", "Artist Two", "Artist Three"]
        );
        assert_eq!(
            artists
                .iter()
                .map(|artist| artist.ids[0].value.as_str())
                .collect::<Vec<_>>(),
            vec![
                "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
                "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
                "cccccccc-cccc-4ccc-8ccc-cccccccccccc",
            ]
        );
        assert_eq!(
            suggested_artists_from_metadata(&ranked, &metadata, 2).len(),
            2
        );
    }

    #[test]
    fn genre_queries_with_a_zero_limit_send_nothing() {
        let client = unqueried_client();

        assert!(genre_top_tracks(&client, "rock", 0).unwrap().is_empty());
        assert!(genre_top_artists(&client, "rock", 0).unwrap().is_empty());
    }

    #[test]
    fn recording_ids_are_read_from_musicbrainz_uris() {
        assert_eq!(
            recording_mbid(
                "https://musicbrainz.org/recording/3c525387-0f7e-47e4-a731-64ce87819717"
            ),
            Some("3c525387-0f7e-47e4-a731-64ce87819717")
        );
        assert_eq!(
            recording_mbid("https://musicbrainz.org/recording/abc?x=1"),
            Some("abc")
        );
        assert_eq!(recording_mbid("https://musicbrainz.org/artist/abc"), None);
        assert_eq!(recording_mbid(""), None);
    }

    #[test]
    fn identifiers_lose_their_query_and_trailing_slash() {
        assert_eq!(
            mbid_from_identifier("https://listenbrainz.org/playlist/6f1b/"),
            Some("6f1b")
        );
        assert_eq!(
            mbid_from_identifier("https://listenbrainz.org/playlist/6f1b?x=1"),
            Some("6f1b")
        );
        assert_eq!(mbid_from_identifier(""), None);
    }
}
