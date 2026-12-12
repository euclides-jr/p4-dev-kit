//! On-demand library browsing and playback through Music Assistant.

use alloc::{
    format,
    string::{String, ToString},
    vec::Vec,
};
use core::net::Ipv4Addr;

use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_net::Stack;
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal};
use embassy_time::{Duration, with_timeout};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::lan_http;

const PORT: u16 = 8095;
pub(crate) const PAGE_SIZE: usize = 6;
const MAX_BODY: usize = 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
const FOLDER_PROBE_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Category {
    Artists,
    Albums,
    Tracks,
    Playlists,
    Folders,
}

impl Category {
    pub(crate) const ALL: [Self; 5] = [
        Self::Artists,
        Self::Albums,
        Self::Tracks,
        Self::Playlists,
        Self::Folders,
    ];

    fn command(self) -> &'static str {
        match self {
            Self::Artists => "music/artists/library_items",
            Self::Albums => "music/albums/library_items",
            Self::Tracks => "music/tracks/library_items",
            Self::Playlists => "music/playlists/library_items",
            Self::Folders => "music/browse",
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ItemId {
    item_id: String,
    provider: String,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Listing {
    Library(Category),
    ArtistAlbums(ItemId),
    AlbumTracks(ItemId),
    PlaylistTracks(ItemId),
    Folder(String),
}

impl Listing {
    fn paginated_by_server(&self) -> bool {
        matches!(self, Self::Library(category) if *category != Category::Folders)
    }

    fn command(&self, offset: usize) -> (&'static str, Value) {
        let detail_args = |id: &ItemId| json!({"item_id": id.item_id, "provider_instance_id_or_domain": id.provider});
        match self {
            Self::Library(Category::Folders) => {
                (Category::Folders.command(), json!({"path": "root"}))
            }
            Self::Folder(path) => (Category::Folders.command(), json!({"path": path})),
            Self::Library(category) => (
                category.command(),
                json!({"limit": PAGE_SIZE + 1, "offset": offset, "summary": true}),
            ),
            Self::ArtistAlbums(id) => ("music/artists/artist_albums", detail_args(id)),
            Self::AlbumTracks(id) => ("music/albums/album_tracks", detail_args(id)),
            Self::PlaylistTracks(id) => ("music/playlists/playlist_tracks", detail_args(id)),
        }
    }
}

#[derive(Clone)]
pub(crate) enum Playback {
    Track(String),
    Folder(String),
}

#[derive(Clone)]
pub(crate) struct Item {
    pub track_uri: Option<String>,
    pub destination: Option<Listing>,
    pub name: String,
    pub subtitle: String,
}

#[derive(Deserialize)]
struct Name {
    name: String,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum MediaType {
    Artist,
    Album,
    Playlist,
    Folder,
    Track,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct MediaItem {
    item_id: String,
    provider: String,
    name: String,
    #[serde(default)]
    artists: Vec<Name>,
    album: Option<Name>,
    owner: Option<String>,
    media_type: Option<MediaType>,
    path: Option<String>,
    uri: Option<String>,
    available: Option<bool>,
    is_playable: Option<bool>,
}

impl MediaItem {
    fn is_parent(&self) -> bool {
        self.media_type == Some(MediaType::Folder)
            && self.name == ".."
            && matches!(self.item_id.as_str(), "root" | "back")
    }

    fn track_uri(&self) -> Option<&str> {
        (self.media_type == Some(MediaType::Track)
            && self.available != Some(false)
            && self.is_playable != Some(false))
        .then(|| self.uri.as_deref().filter(|uri| !uri.is_empty()))
        .flatten()
    }

    fn into_item(self, listing: &Listing) -> Option<Item> {
        // The UI remembers its parent views and their page offsets.
        if self.is_parent() {
            return None;
        }
        let track_uri = self.track_uri().map(String::from);
        let id = ItemId {
            item_id: self.item_id,
            provider: self.provider,
        };
        let destination = match listing {
            Listing::Library(Category::Artists) => Some(Listing::ArtistAlbums(id)),
            Listing::Library(Category::Albums) | Listing::ArtistAlbums(_) => {
                Some(Listing::AlbumTracks(id))
            }
            Listing::Library(Category::Playlists) => Some(Listing::PlaylistTracks(id)),
            Listing::Library(Category::Folders) | Listing::Folder(_) => match self.media_type {
                Some(MediaType::Folder) => self
                    .path
                    .filter(|path| !path.is_empty())
                    .map(Listing::Folder),
                Some(MediaType::Artist) => Some(Listing::ArtistAlbums(id)),
                Some(MediaType::Album) => Some(Listing::AlbumTracks(id)),
                Some(MediaType::Playlist) => Some(Listing::PlaylistTracks(id)),
                Some(MediaType::Track | MediaType::Other) | None => None,
            },
            Listing::Library(Category::Tracks)
            | Listing::AlbumTracks(_)
            | Listing::PlaylistTracks(_) => None,
        };
        let subtitle = if self.media_type == Some(MediaType::Folder) {
            "Folder".into()
        } else {
            self.artists
                .into_iter()
                .next()
                .or(self.album)
                .map(|item| item.name)
                .or(self.owner)
                .unwrap_or_default()
        };
        Some(Item {
            track_uri,
            destination,
            name: self.name,
            subtitle,
        })
    }
}

fn leaf_tracks(items: &[MediaItem]) -> Option<Vec<&str>> {
    // A provider can set is_playable on a folder that still has subfolders.
    if items
        .iter()
        .any(|item| item.media_type == Some(MediaType::Folder) && !item.is_parent())
    {
        return None;
    }
    let tracks: Vec<_> = items.iter().filter_map(MediaItem::track_uri).collect();
    (!tracks.is_empty()).then_some(tracks)
}

pub(crate) struct Page {
    pub items: Vec<Item>,
    pub has_next: bool,
}

impl Page {
    fn from_items(items: &[Item], offset: usize) -> Self {
        let remaining = items.get(offset..).unwrap_or_default();
        Self {
            items: remaining.iter().take(PAGE_SIZE).cloned().collect(),
            has_next: remaining.len() > PAGE_SIZE,
        }
    }
}

#[derive(Debug)]
pub(crate) enum Error {
    MissingToken,
    InvalidAddress,
    AccessDenied,
    Offline,
    Connection,
    Http(u16),
    InvalidResponse,
    ResponseTooLarge,
    MissingPlayer,
    PlayerUnavailable,
    NoPlayableTracks,
}

impl Error {
    pub(crate) fn message(&self) -> &'static str {
        match self {
            Self::MissingToken => "Set MUSIC_ASSISTANT_TOKEN to browse the library",
            Self::InvalidAddress => "Check MUSIC_ASSISTANT_IP",
            Self::AccessDenied => "Music Assistant denied library access",
            Self::Offline => "Wi-Fi is offline",
            Self::Connection => "Could not reach Music Assistant",
            Self::Http(_) => "Music Assistant could not load this list",
            Self::InvalidResponse => "Music Assistant returned an invalid list",
            Self::ResponseTooLarge => "This list is too large to load",
            Self::MissingPlayer => "Set MUSIC_ASSISTANT_PLAYER_ID",
            Self::PlayerUnavailable => "The P4 player is unavailable",
            Self::NoPlayableTracks => "Folder has no playable tracks or contains subfolders",
        }
    }

    pub(crate) fn can_retry(&self) -> bool {
        !matches!(
            self,
            Self::MissingToken | Self::InvalidAddress | Self::AccessDenied | Self::ResponseTooLarge
        )
    }
}

struct Request {
    id: u32,
    listing: Listing,
    offset: usize,
}

type Reply = (u32, Result<Page, Error>);
static REQUEST: Signal<CriticalSectionRawMutex, Request> = Signal::new();
static REPLY: Signal<CriticalSectionRawMutex, Reply> = Signal::new();

static PLAY_REQUEST: Signal<CriticalSectionRawMutex, Playback> = Signal::new();
static PLAY_REPLY: Signal<CriticalSectionRawMutex, Result<(), Error>> = Signal::new();
static PLAYABLE_FOLDERS: Signal<CriticalSectionRawMutex, (u32, u8)> = Signal::new();

pub(crate) fn play(target: Playback) {
    PLAY_REQUEST.signal(target);
}

pub(crate) fn take_play_reply() -> Option<Result<(), Error>> {
    PLAY_REPLY.try_take()
}

pub(crate) fn take_playable_folders() -> Option<(u32, u8)> {
    PLAYABLE_FOLDERS.try_take()
}

pub(crate) fn request(id: u32, listing: Listing, offset: usize) {
    REQUEST.signal(Request {
        id,
        listing,
        offset,
    });
}

pub(crate) fn take_reply() -> Option<Reply> {
    REPLY.try_take()
}

struct Endpoint {
    address: Ipv4Addr,
    token: &'static str,
}

impl Endpoint {
    fn configured() -> Result<Self, Error> {
        let token = option_env!("MUSIC_ASSISTANT_TOKEN")
            .map(str::trim)
            .filter(|token| !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic()))
            .ok_or(Error::MissingToken)?;
        let address = option_env!("MUSIC_ASSISTANT_IP")
            .or(option_env!("SENDSPIN_SERVER_IP"))
            .ok_or(Error::InvalidAddress)?
            .parse()
            .map_err(|_| Error::InvalidAddress)?;
        Ok(Self { address, token })
    }
}

pub(crate) fn configuration_error() -> Option<Error> {
    Endpoint::configured().err()
}

pub(crate) fn start(spawner: Spawner, stack: Stack<'static>) {
    if let Ok(endpoint) = Endpoint::configured() {
        spawner.spawn(run(stack, endpoint).unwrap());
    }
}

enum Job {
    Browse(Request),
    Play(Playback),
}

async fn next_job() -> Job {
    match select(PLAY_REQUEST.wait(), REQUEST.wait()).await {
        Either::First(target) => Job::Play(target),
        Either::Second(request) => Job::Browse(request),
    }
}

#[embassy_executor::task]
async fn run(stack: Stack<'static>, endpoint: Endpoint) {
    let mut detail: Option<(Listing, Vec<Item>)> = None;
    let mut next = None;
    loop {
        let job = match next.take() {
            Some(request) => Job::Browse(request),
            None => next_job().await,
        };
        let request = match job {
            Job::Browse(request) => request,
            Job::Play(target) => {
                PLAY_REPLY.signal(start_playback(stack, &endpoint, target).await);
                continue;
            }
        };
        let result = if let Some((_, items)) = detail
            .as_ref()
            .filter(|(listing, _)| *listing == request.listing && request.offset != 0)
        {
            Ok(Page::from_items(items, request.offset))
        } else {
            detail = None;
            load_page(stack, &endpoint, &request).await.map(|items| {
                if !request.listing.paginated_by_server() {
                    let page = Page::from_items(&items, request.offset);
                    detail = Some((request.listing, items));
                    page
                } else {
                    Page::from_items(&items, 0)
                }
            })
        };
        match result {
            Ok(page) => {
                let paths: Vec<_> = page
                    .items
                    .iter()
                    .enumerate()
                    .filter_map(|(index, item)| match &item.destination {
                        Some(Listing::Folder(path)) => Some((index, path.clone())),
                        _ => None,
                    })
                    .collect();
                REPLY.signal((request.id, Ok(page)));
                next = probe_folders(stack, &endpoint, request.id, paths).await;
            }
            Err(error) => {
                if let Error::Http(status) = error {
                    log::info!("Music Assistant library request failed: HTTP {status}");
                } else {
                    log::info!("Music Assistant library request failed: {error:?}");
                }
                REPLY.signal((request.id, Err(error)));
            }
        }
    }
}

async fn probe_folders(
    stack: Stack<'_>,
    endpoint: &Endpoint,
    request_id: u32,
    paths: Vec<(usize, String)>,
) -> Option<Request> {
    let mut playable = 0;
    for (index, path) in paths {
        loop {
            let probe = browse_folder(stack, endpoint, &path, FOLDER_PROBE_TIMEOUT);
            match select(next_job(), probe).await {
                Either::First(Job::Browse(request)) => return Some(request),
                Either::First(Job::Play(target)) => {
                    PLAY_REPLY.signal(start_playback(stack, endpoint, target).await);
                }
                Either::Second(result) => {
                    if result.is_ok_and(|items| leaf_tracks(&items).is_some()) {
                        playable |= 1 << index;
                        PLAYABLE_FOLDERS.signal((request_id, playable));
                    }
                    break;
                }
            }
        }
    }
    None
}

async fn load_page(
    stack: Stack<'_>,
    endpoint: &Endpoint,
    request: &Request,
) -> Result<Vec<Item>, Error> {
    with_timeout(Duration::from_secs(5), stack.wait_config_up())
        .await
        .map_err(|_| Error::Offline)?;
    let (command, args) = request.listing.command(request.offset);
    let response = api(stack, endpoint, command, args, REQUEST_TIMEOUT).await?;
    let items =
        serde_json::from_slice::<Vec<MediaItem>>(&response).map_err(|_| Error::InvalidResponse)?;
    Ok(items
        .into_iter()
        .filter_map(|item| item.into_item(&request.listing))
        .collect())
}

async fn browse_folder(
    stack: Stack<'_>,
    endpoint: &Endpoint,
    path: &str,
    timeout: Duration,
) -> Result<Vec<MediaItem>, Error> {
    let response = api(
        stack,
        endpoint,
        Category::Folders.command(),
        json!({"path": path}),
        timeout,
    )
    .await?;
    serde_json::from_slice(&response).map_err(|_| Error::InvalidResponse)
}

#[derive(Deserialize)]
struct Queue {
    queue_id: String,
    available: bool,
}

async fn start_playback(
    stack: Stack<'_>,
    endpoint: &Endpoint,
    target: Playback,
) -> Result<(), Error> {
    let player = option_env!("MUSIC_ASSISTANT_PLAYER_ID")
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or(Error::MissingPlayer)?;
    with_timeout(Duration::from_secs(5), stack.wait_config_up())
        .await
        .map_err(|_| Error::Offline)?;
    let (media, option) = match target {
        Playback::Track(uri) => (json!(uri), "play"),
        Playback::Folder(path) => {
            let items = browse_folder(stack, endpoint, &path, REQUEST_TIMEOUT).await?;
            let tracks = leaf_tracks(&items).ok_or(Error::NoPlayableTracks)?;
            // Replace and start playback in the same request.
            (json!(tracks), "replace")
        }
    };
    let response = api(
        stack,
        endpoint,
        "player_queues/get_active_queue",
        json!({"player_id": player}),
        REQUEST_TIMEOUT,
    )
    .await?;
    let queue = serde_json::from_slice::<Option<Queue>>(&response)
        .map_err(|_| Error::InvalidResponse)?
        .filter(|queue| queue.available && !queue.queue_id.is_empty())
        .ok_or(Error::PlayerUnavailable)?;
    api(
        stack,
        endpoint,
        "player_queues/play_media",
        json!({"queue_id": queue.queue_id, "media": media, "option": option}),
        REQUEST_TIMEOUT,
    )
    .await?;
    Ok(())
}

async fn api(
    stack: Stack<'_>,
    endpoint: &Endpoint,
    command: &str,
    args: Value,
    timeout: Duration,
) -> Result<Vec<u8>, Error> {
    let message = http_request(endpoint, command, args);
    let response = with_timeout(
        timeout,
        lan_http::exchange(
            stack,
            (endpoint.address, PORT),
            message.as_bytes(),
            MAX_BODY,
        ),
    )
    .await
    .map_err(|_| Error::Connection)?
    .map_err(|error| match error {
        lan_http::Error::Connection => Error::Connection,
        lan_http::Error::InvalidResponse => Error::InvalidResponse,
        lan_http::Error::ResponseTooLarge => Error::ResponseTooLarge,
    })?;
    match response.status {
        200 => Ok(response.body),
        401 | 403 => Err(Error::AccessDenied),
        status => Err(Error::Http(status)),
    }
}

fn http_request(endpoint: &Endpoint, command: &str, args: Value) -> String {
    let body = json!({"message_id": "1", "command": command, "args": args}).to_string();
    // The local HTTP/1.0 endpoint returns a Content-Length and never chunks a response.
    format!(
        "POST /api HTTP/1.0\r\nHost: {}:{PORT}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        endpoint.address,
        endpoint.token,
        body.len(),
    )
}
