use std::{
   sync::{
      Mutex,
      OnceLock,
      PoisonError,
   },
   time::{
      Duration,
      Instant,
   },
};

use phoenix_runtime::{
   SpotifyError,
   SpotifyRepeat,
   SpotifyState,
   fetch::{
      Request,
      Response,
   },
};
use phoenix_sigs::locate::{
   CodePatch,
   apply_all,
   spotify,
};
use serde::Deserialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tweak {
   NoAutoPause,
   IdleActivity,
}

impl Tweak {
   const fn index(self) -> usize {
      match self {
         Self::NoAutoPause => 0,
         Self::IdleActivity => 1,
      }
   }
}

static PATCHES: [OnceLock<CodePatch>; 2] = [OnceLock::new(), OnceLock::new()];
static HOLDERS_PER_TWEAK: Mutex<[usize; 2]> = Mutex::new([0; 2]);

pub fn install(ix: &crate::located::LazyIndex<'_>) {
   let found = [
      (
         Tweak::NoAutoPause,
         crate::located::get("spotify::auto_pause", || spotify::auto_pause(ix)),
      ),
      (
         Tweak::IdleActivity,
         crate::located::get("spotify::idle_activity", || spotify::idle_activity(ix)),
      ),
   ];
   for (tweak, patch) in found {
      match patch {
         Ok(patch) => {
            let _ = PATCHES[tweak.index()].set(patch);
         },
         Err(err) => log::warn!("spotify {tweak:?}: {err}, left as Discord ships it"),
      }
   }
}

pub fn ready(tweak: Tweak) -> bool {
   PATCHES[tweak.index()].get().is_some()
}

/// Takes a hold on `tweak`, patching it in on the first one. False when this
/// build's site was not found or not writable.
pub fn acquire(tweak: Tweak) -> bool {
   let Some(patch) = PATCHES[tweak.index()].get() else {
      return false;
   };
   let mut holders = HOLDERS_PER_TWEAK
      .lock()
      .unwrap_or_else(PoisonError::into_inner);
   if holders[tweak.index()] == 0 && !write(tweak, patch, true) {
      return false;
   }
   holders[tweak.index()] += 1;
   true
}

/// Drops a hold [`acquire`] took, restoring Discord's code after the last.
pub fn release(tweak: Tweak) {
   let Some(patch) = PATCHES[tweak.index()].get() else {
      return;
   };
   let mut holders = HOLDERS_PER_TWEAK
      .lock()
      .unwrap_or_else(PoisonError::into_inner);
   let held = &mut holders[tweak.index()];
   *held = held.saturating_sub(1);
   if *held == 0 {
      write(tweak, patch, false);
   }
   // Held through the write, so an acquire cannot patch in between.
   drop(holders);
}

/// The player endpoints every control below steers.
const PLAYER: &str = "https://api.spotify.com/v1/me/player";

/// A Spotify credential and when it stops working.
struct Token {
   user:    u64,
   value:   String,
   expires: Instant,
}

static TOKEN: Mutex<Option<Token>> = Mutex::new(None);
/// The last active device a state answer named, so a control can say which
/// device it means instead of trusting Spotify to pick the active one.
static DEVICE: Mutex<Option<(u64, String)>> = Mutex::new(None);

#[derive(Deserialize)]
struct Connection {
   #[serde(default)]
   id:   Option<String>,
   #[serde(default)]
   #[serde(rename = "type")]
   kind: Option<String>,
}

fn active_user() -> Option<u64> {
   match phoenix_runtime::platform()?.front_account() {
      phoenix_runtime::account::FrontAccount::User(user) => Some(user),
      phoenix_runtime::account::FrontAccount::NotReady
      | phoenix_runtime::account::FrontAccount::Untracked => None,
   }
}

/// Discord gives the Spotify connection id as part of the current user's
/// connections list; its access-token route needs both the service and id.
fn spotify_connection_id() -> Result<String, SpotifyError> {
   let sent = crate::discord::send("GET", "/users/@me/connections", Vec::new(), Vec::new())
      .map_err(|_| SpotifyError::Failed)?;
   if sent.status == 404 {
      return Err(SpotifyError::Unavailable);
   }
   if !(200..300).contains(&sent.status) {
      return Err(SpotifyError::Failed);
   }
   let connections: Vec<Option<Connection>> =
      serde_json::from_slice(&sent.body).map_err(|_| SpotifyError::Failed)?;
   connections
      .into_iter()
      .find_map(|connection| {
         let connection = connection?;
         let id = connection.id.filter(|id| !id.is_empty())?;
         connection
            .kind
            .as_deref()
            .is_some_and(|kind| kind.eq_ignore_ascii_case("spotify"))
            .then_some(id)
      })
      .ok_or(SpotifyError::Unavailable)
}

fn clear_device() {
   *DEVICE.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

/// The account's Spotify credential, fetched through Discord's own session
/// when the cached one has run out. `Unavailable` when nothing is linked.
fn access_token() -> Result<String, SpotifyError> {
   let user = active_user();
   let account_changed = {
      let mut held = TOKEN.lock().unwrap_or_else(PoisonError::into_inner);
      if let Some(token) = held.as_ref()
         && Some(token.user) == user
         && token.expires > Instant::now() + Duration::from_secs(60)
      {
         return Ok(token.value.clone());
      }
      let account_changed = held.as_ref().is_some_and(|token| Some(token.user) != user);
      *held = None;
      account_changed
   };
   if account_changed {
      clear_device();
   }
   let connection_id = match spotify_connection_id() {
      Ok(id) => id,
      Err(error) => {
         clear_device();
         return Err(error);
      },
   };
   if active_user() != user {
      clear_device();
      return Err(SpotifyError::Unavailable);
   }
   #[derive(Deserialize)]
   struct Granted {
      access_token: String,
      expires_in:   Option<u64>,
   }
   let path = format!(
      "/users/@me/connections/spotify/{}/access-token",
      phoenix_runtime::console::url_encoded(&connection_id),
   );
   let sent = crate::discord::send("GET", &path, Vec::new(), Vec::new())
      .map_err(|_| SpotifyError::Failed)?;
   if sent.status == 404 {
      clear_device();
      return Err(SpotifyError::Unavailable);
   }
   if !(200..300).contains(&sent.status) {
      return Err(SpotifyError::Failed);
   }
   let granted: Granted =
      serde_json::from_slice(&sent.body).map_err(|_| SpotifyError::Failed)?;
   if granted.access_token.is_empty() || active_user() != user {
      clear_device();
      return Err(SpotifyError::Unavailable);
   }
   let expires = Instant::now()
      .checked_add(Duration::from_secs(granted.expires_in.unwrap_or(3600)))
      .ok_or(SpotifyError::Failed)?;
   let value = granted.access_token;
   if let Some(user) = user {
      let mut held = TOKEN.lock().unwrap_or_else(PoisonError::into_inner);
      if let Some(token) = held.as_ref()
         && token.user == user
         && token.expires > Instant::now() + Duration::from_secs(60)
      {
         return Ok(token.value.clone());
      }
      *held = Some(Token {
         user,
         value: value.clone(),
         expires,
      });
   }
   Ok(value)
}

fn forget_token(value: &str) {
   let mut held = TOKEN.lock().unwrap_or_else(PoisonError::into_inner);
   if held.as_ref().is_some_and(|token| token.value == value) {
      *held = None;
   }
}

/// Sends one player request with the account's credential. A 401 means the
/// cached credential died early, so it is dropped and the request retried
/// once with a fresh one.
fn request(method: &str, route: &str) -> Result<Response, SpotifyError> {
   let sent = |token: &str| {
      crate::fetch::send(&Request {
         url:              format!("{PLAYER}{route}"),
         method:           method.to_owned(),
         headers:          vec![(
            "Authorization".to_owned(),
            format!("Bearer {token}"),
         )],
         body:             None,
         follow_redirects: false,
      })
      .map_err(|_| SpotifyError::Failed)
   };
   let token = access_token()?;
   let first = sent(&token)?;
   if first.status != 401 {
      return Ok(first);
   }
   forget_token(&token);
   let token = access_token()?;
   let second = sent(&token)?;
   if second.status == 401 {
      forget_token(&token);
      return Err(SpotifyError::Failed);
   }
   Ok(second)
}

/// `route` with the last active device named, when a state answer named one.
fn routed(route: &str) -> String {
   let Some(user) = active_user() else {
      return route.to_owned();
   };
   let device = DEVICE.lock().unwrap_or_else(PoisonError::into_inner);
   device.as_ref().map_or_else(
      || route.to_owned(),
      |(owner, id)| {
         if *owner != user {
            return route.to_owned();
         }
         let id = phoenix_runtime::console::url_encoded(id);
         format!(
            "{route}{}device_id={id}",
            if route.contains('?') { '&' } else { '?' },
         )
      },
   )
}

/// Why a player answer refused, in the interface's terms. Spotify's own
/// message is read for Premium only; nothing else from the body is shown.
fn refused(sent: &Response) -> SpotifyError {
   match sent.status {
      404 => SpotifyError::NoDevice,
      403 if String::from_utf8_lossy(&sent.body)
         .to_ascii_lowercase()
         .contains("premium")
      =>
      {
         SpotifyError::PremiumRequired
      },
      _ => SpotifyError::Failed,
   }
}

/// Runs one control and answers whether Spotify took it. 202 is a skip
/// Spotify has taken, as the web client's own controls learned.
fn control(method: &str, route: &str) -> Result<(), SpotifyError> {
   let sent = request(method, &routed(route))?;
   if (200..300).contains(&sent.status) {
      Ok(())
   } else {
      Err(refused(&sent))
   }
}

#[derive(Deserialize)]
struct Player {
   #[serde(default)]
   is_playing:    bool,
   progress_ms:   Option<u64>,
   #[serde(default)]
   shuffle_state: bool,
   #[serde(default)]
   repeat_state:  String,
   device:        Option<PlayerDevice>,
   item:          Option<PlayerItem>,
}

#[derive(Deserialize)]
struct PlayerDevice {
   id:             Option<String>,
   name:           Option<String>,
   volume_percent: Option<u32>,
   #[serde(default)]
   is_active:      bool,
}

#[derive(Deserialize)]
struct PlayerItem {
   #[serde(default, rename = "type")]
   kind:        String,
   id:          Option<String>,
   #[serde(default)]
   name:        String,
   duration_ms: Option<u64>,
   album:       Option<PlayerAlbum>,
   artists:     Option<Vec<PlayerArtist>>,
}

#[derive(Deserialize)]
struct PlayerAlbum {
   id:     Option<String>,
   #[serde(default)]
   name:   String,
   #[serde(default)]
   images: Vec<PlayerImage>,
}

#[derive(Deserialize)]
struct PlayerImage {
   url: String,
}

#[derive(Deserialize)]
struct PlayerArtist {
   #[serde(default)]
   name: String,
}

/// The account's player state, or why there is none to read. An empty title
/// means the device has nothing loaded.
pub fn player_state() -> Result<SpotifyState, SpotifyError> {
   let account = active_user();
   *DEVICE.lock().unwrap_or_else(PoisonError::into_inner) = None;
   let sent = match request("GET", "") {
      Ok(sent) => sent,
      Err(error) => {
         *DEVICE.lock().unwrap_or_else(PoisonError::into_inner) = None;
         return Err(error);
      },
   };
   if sent.status == 204 {
      *DEVICE.lock().unwrap_or_else(PoisonError::into_inner) = None;
      return Err(SpotifyError::NoDevice);
   }
   if !(200..300).contains(&sent.status) {
      return Err(refused(&sent));
   }
   let player: Player = match serde_json::from_slice(&sent.body) {
      Ok(player) => player,
      Err(_) => return Err(SpotifyError::Failed),
   };
   let device_id = player
      .device
      .as_ref()
      .filter(|device| device.is_active)
      .and_then(|device| device.id.clone())
      .filter(|id| !id.is_empty());
   let owner = account.filter(|user| active_user() == Some(*user));
   *DEVICE.lock().unwrap_or_else(PoisonError::into_inner) =
      owner.zip(device_id);
   let item = player.item.ok_or(SpotifyError::Unavailable)?;
   if item.name.is_empty() {
      return Err(SpotifyError::Unavailable);
   }
   Ok(SpotifyState {
      is_playing: player.is_playing,
      progress_ms: player.progress_ms,
      duration_ms: item.duration_ms,
      track_id: (item.kind == "track").then(|| item.id.clone()).flatten(),
      item_type: Some(item.kind),
      title: item.name,
      artists: item.artists.as_ref().map_or_else(String::new, |artists| {
         artists
            .iter()
            .filter(|artist| !artist.name.is_empty())
            .map(|artist| artist.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
      }),
      album_id: item.album.as_ref().and_then(|album| album.id.clone()),
      album_name: item
         .album
         .as_ref()
         .map(|album| album.name.clone())
         .filter(|name| !name.is_empty()),
      image_url: item.album.as_ref().and_then(|album| album.images.first()).map(|image| image.url.clone()),
      shuffle: player.shuffle_state,
      repeat: match player.repeat_state.as_str() {
         "context" => SpotifyRepeat::Context,
         "track" => SpotifyRepeat::Track,
         _ => SpotifyRepeat::Off,
      },
      volume_percent: player
         .device
         .as_ref()
         .and_then(|device| device.volume_percent),
      device_name: player
         .device
         .as_ref()
         .and_then(|device| device.name.clone()),
   })
}

pub fn play() -> Result<(), SpotifyError> {
   control("PUT", "/play")
}

pub fn pause() -> Result<(), SpotifyError> {
   control("PUT", "/pause")
}

pub fn next() -> Result<(), SpotifyError> {
   control("POST", "/next")
}

pub fn previous() -> Result<(), SpotifyError> {
   control("POST", "/previous")
}

pub fn seek(position_ms: u64) -> Result<(), SpotifyError> {
   control("PUT", &format!("/seek?position_ms={position_ms}"))
}

pub fn set_shuffle(on: bool) -> Result<(), SpotifyError> {
   control("PUT", &format!("/shuffle?state={on}"))
}

pub fn set_repeat(repeat: SpotifyRepeat) -> Result<(), SpotifyError> {
   let state = match repeat {
      SpotifyRepeat::Off => "off",
      SpotifyRepeat::Context => "context",
      SpotifyRepeat::Track => "track",
   };
   control("PUT", &format!("/repeat?state={state}"))
}

pub fn set_volume(percent: u32) -> Result<(), SpotifyError> {
   control("PUT", &format!("/volume?volume_percent={}", percent.min(100)))
}

fn write(tweak: Tweak, patch: &CodePatch, on: bool) -> bool {
   let Some(state) = phoenix_runtime::state() else {
      return false;
   };
   // SAFETY: the locator patches one x86 opcode byte or one aligned arm64
   // instruction, so a thread at the site runs the old or the new
   // instruction whole.
   unsafe { apply_all(&state.image, std::slice::from_ref(patch), on) }
      .inspect_err(|err| log::error!("spotify {tweak:?}: {err}"))
      .is_ok()
}
