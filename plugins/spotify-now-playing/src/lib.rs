//! Shows the Spotify activity Phoenix publishes for the signed-in account,
//! with the account's own playback controls where the platform has a player.
//!
//! The activity comes from Discord's gateway, so the plugin never sees a
//! Spotify credential. Transport, seek and volume go through the `spotify`
//! grant, whose host side keeps the credential in memory only and answers
//! with a player state or why there is none. Without a player the panel
//! still shows the track, its cover art from Spotify's public sample page,
//! and its copy and open links. No button is drawn for a control the host
//! did not answer for.

use std::{
   cell::RefCell,
   future::Future,
};

use exports::sunbird::plugin::ui_handler;
use sunbird::plugin::{
   gateway::{
      Filter,
      Payload,
      Subscription,
      subscribe,
   },
   host::{
      current_user,
      now,
      sleep,
   },
   http::{
      Method as HttpMethod,
      Request as HttpRequest,
      fetch,
   },
   json::Value as JsonValue,
   log::{
      Level,
      write,
   },
   spotify,
   types::{
      Icon,
      Place,
   },
   ui::{
      Align,
      Button,
      ButtonStyle,
      Component,
      Dialog,
      DialogSize,
      Image,
      Mounted,
      Node,
      Panel,
      PanelButton,
      PanelProgress,
      Slider,
      Space,
      Stack,
      Text,
      TextStyle,
      UiError,
      UserPanel,
      add_user_panel,
      copy,
      open_dialog,
      open_url,
      toast,
   },
};
use sunbird_sdk::Event;

#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "restart-on-previous",
      title = "Previous restarts the track",
      description = "Pressing Previous goes back to the start of the track instead of skipping, \
                     while more than three seconds have played",
      default = true
   )]
   restart_on_previous: bool,
   #[setting(
      key = "spotify-uris",
      title = "Open with spotify: links",
      description = "Open tracks with a spotify: link for the desktop app instead of an \
                     open.spotify.com page",
      default = false
   )]
   spotify_uris:        bool,
}

const COPY_LINK: u32 = 1;
const OPEN_LINK: u32 = 2;
const OPEN_MENU: u32 = 3;
const SHUFFLE: u32 = 4;
const PREVIOUS: u32 = 5;
const PLAY_PAUSE: u32 = 6;
const NEXT: u32 = 7;
const REPEAT: u32 = 8;
const DIALOG_COPY: u32 = 9;
const DIALOG_OPEN: u32 = 10;
const SEEK_SLIDER: u32 = 11;
const VOLUME_SLIDER: u32 = 12;
const DIALOG_TEXT: u32 = 13;
const IMAGE_TOGGLE: u32 = 14;
const SEEK_BAR: u32 = 15;
const ACTION_BITS: u32 = 8;
const ACTION_MASK: u32 = (1 << ACTION_BITS) - 1;
const UI_GENERATION_MASK: u64 = (1 << (u32::BITS - ACTION_BITS)) - 1;

/// One Spotify activity, as the panel draws it.
#[derive(Clone, PartialEq, Eq)]
struct Track {
   title:     String,
   artists:   String,
   album:     Option<String>,
   album_id:  Option<String>,
   artist_id: Option<String>,
   track_id:  Option<String>,
   /// The track's `open.spotify.com` page, when its id is one.
   link:      Option<String>,
   start:     u64,
   end:       u64,
}

/// What the host's player last answered, when it answered at all.
#[derive(Clone)]
struct Player {
   is_playing:  bool,
   shuffle:     bool,
   repeat:      spotify::RepeatState,
   volume:      Option<u32>,
   position:    Option<u64>,
   duration:    Option<u64>,
   device:      Option<String>,
   observed_at: u64,
}

enum PlayerRefresh {
   Current(bool),
   Superseded(bool),
}

/// The seek and volume dialog while it is on screen. Its sliders need no
/// handle from here: they stay in the mounted tree, and dragging one sends
/// its value to this plugin.
struct Controls {
   _mounted: Mounted,
   status:   Node,
}

#[derive(Default)]
struct State {
   hooks:          Vec<Subscription>,
   panel:          Option<UserPanel>,
   me:             Option<u64>,
   track:          Option<Track>,
   player:         Option<Player>,
   /// Cover art fetched for the current track, when the player named none.
   image:          Option<String>,
   cover_expanded: bool,
   paused_since:   Option<u64>,
   poll_failures:  u8,
   dialog:         Option<Controls>,
   last_seek:      u64,
   last_volume:    u64,
   pending_seek:   Option<u64>,
   pending_volume: Option<u32>,
   seek_flush:     Option<u64>,
   volume_flush:   Option<u64>,
   slider_serial:  u64,
   dialog_epoch:   u64,
   dialog_counter: u64,
   player_request: u64,
   /// Bumped whenever the shown track is replaced, so a redraw loop from an
   /// older track knows its panel is gone even after the player's answers
   /// have folded into the track it enriched.
   epoch:          u64,
   /// Bumped whenever a rendered action stops belonging to the visible track
   /// or account, so queued UI events cannot act on its replacement.
   ui_epoch:       u64,
}

thread_local! {
   static STATE: RefCell<State> = RefCell::default();
}

fn action_tag(action: u32, ui_epoch: u64) -> u32 {
   (((ui_epoch & UI_GENERATION_MASK) as u32) << ACTION_BITS) | (action & ACTION_MASK)
}

fn action_context(tag: u32) -> Option<(u32, u64, u64)> {
   let user = current_user();
   STATE.with_borrow(|state| {
      let generation = (state.ui_epoch & UI_GENERATION_MASK) as u32;
      ((tag >> ACTION_BITS) == generation && state.me == user).then_some((
         tag & ACTION_MASK,
         state.epoch,
         state.ui_epoch,
      ))
   })
}

fn dialog_action(tag: u32) -> bool {
   matches!(
      tag & ACTION_MASK,
      DIALOG_COPY | DIALOG_OPEN | SEEK_SLIDER | VOLUME_SLIDER
   )
}

fn dialog_context(tag: u32) -> Option<(u32, u64, u64)> {
   let user = current_user();
   STATE.with_borrow(|state| {
      let generation = (state.dialog_epoch & UI_GENERATION_MASK) as u32;
      ((tag >> ACTION_BITS) == generation && state.dialog.is_some() && state.me == user)
         .then_some((tag & ACTION_MASK, state.epoch, state.ui_epoch))
   })
}

fn cancel_sliders(state: &mut State) {
   state.last_seek = 0;
   state.last_volume = 0;
   state.pending_seek = None;
   state.pending_volume = None;
   state.seek_flush = None;
   state.volume_flush = None;
}

fn action_is_current(expected_epoch: u64, ui_epoch: u64) -> bool {
   let user = current_user();
   STATE.with_borrow(|state| {
      state.epoch == expected_epoch && state.ui_epoch == ui_epoch && state.me == user
   })
}

/// `M:SS`, or `H:MM:SS` past an hour.
fn format(ms: u64) -> String {
   let seconds = ms / 1000;
   let minutes = seconds / 60;
   if minutes >= 60 {
      format!("{}:{:02}:{:02}", minutes / 60, minutes % 60, seconds % 60)
   } else {
      format!("{minutes}:{:02}", seconds % 60)
   }
}

/// A Material shape as a full SVG icon button.
fn icon(path: &str) -> Option<Icon> {
   Some(Icon::Svg(format!(
      "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\" \
       fill=\"currentColor\"><path d=\"{path}\"/></svg>"
   )))
}

/// Repeat icon with a `"1"` badge inside the loop for `RepeatState::Track`.
fn repeat_one_icon() -> Option<Icon> {
   Some(Icon::Svg(format!(
      "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\" \
       fill=\"currentColor\"><path d=\"{REPEAT_PATH}\"/><text x=\"12\" y=\"15.5\" \
       text-anchor=\"middle\" font-size=\"9\" font-weight=\"700\" \
       fill=\"currentColor\">1</text></svg>"
   )))
}

/// Truncate `text` to at most `max_chars` characters, appending `"..."` if cut.
fn truncate(text: &str, max_chars: usize) -> String {
   if text.chars().count() <= max_chars {
      return text.to_owned();
   }
   let mut out: String = text.chars().take(max_chars.saturating_sub(3)).collect();
   out.push_str("...");
   out
}

const SHUFFLE_PATH: &str =
   "M10.59 9.17L6.12 4.7c-.39-.39-1.02-.39-1.41 0-.39.39-.39 1.02 0 1.41l4.46 4.46 \
    1.42-1.4zm4.76-4.32l1.19 1.19L4.7 17.88c-.39.39-1.02.39-1.41 0-.39-.39-1.02-.39-1.41 0L17.96 \
    7.46l1.19 1.19c.31.31.85.09.85-.36V4.5c0-.28-.22-.5-.5-.5h-3.79c-.45 0-.67.54-.36.85zm-.52 \
    8.56l-1.41 1.41 3.13 3.13-1.2 1.2c-.31.31-.09.85.36.85h3.79c.28 0 \
    .5-.22.5-.5v-3.79c0-.45-.54-.67-.85-.35l-1.19 1.19-3.13-3.14z";
const PREVIOUS_PATH: &str =
   "M7 6c.55 0 1 .45 1 1v10c0 .55-.45 1-1 1s-1-.45-1-1V7c0-.55.45-1 1-1zm3.66 6.82l5.77 \
    4.07c.66.47 1.58-.01 1.58-.82V7.93c0-.81-.91-1.28-1.58-.82l-5.77 4.07c-.57.4-.57 1.24 0 1.64z";
const PLAY_PATH: &str = "M8 6.82v10.36c0 .79.87 1.27 1.54.84l8.14-5.18c.62-.39.62-1.29 \
                         0-1.69L9.54 5.98C8.87 5.55 8 6.03 8 6.82z";
const PAUSE_PATH: &str = "M8 19c1.1 0 2-.9 2-2V7c0-1.1-.9-2-2-2s-2 .9-2 2v10c0 1.1.9 2 2 \
                          2zm6-12v10c0 1.1.9 2 2 2s2-.9 2-2V7c0-1.1-.9-2-2-2s-2 .9-2 2z";
const NEXT_PATH: &str = "M7.58 16.89l5.77-4.07c.56-.4.56-1.24 0-1.63L7.58 7.11C6.91 6.65 6 7.12 6 \
                         7.93v8.14c0 .81.91 1.28 1.58.82zM16 7v10c0 .55.45 1 1 1s1-.45 \
                         1-1V7c0-.55-.45-1-1-1s-1 .45-1 1z";
const REPEAT_PATH: &str = "M7 7h10v1.79c0 .45.54.67.85.35l2.79-2.79c.2-.2.2-.51 \
                           0-.71l-2.79-2.79c-.31-.31-.85-.09-.85.36V5H6c-.55 0-1 .45-1 1v4c0 \
                           .55.45 1 1 1s1-.45 1-1V7zm10 10H7v-1.79c0-.45-.54-.67-.85-.35l-2.79 \
                           2.79c-.2.2-.2.51 0 .71l2.79 2.79c.31.31.85.09.85-.36V19h11c.55 0 1-.45 \
                           1-1v-4c0-.55-.45-1-1-1s-1 .45-1 1v3z";
const TUNE_PATH: &str = "M3 17v2h6v-2H3zM3 5v2h10V5H3zm10 16v-2h8v-2h-8v-2h-2v6h2zM7 \
                         9v2H3v2h4v2h2V9H7zm14 4v-2H11v2h10zm-6-4h2V7h4V5h-4V3h-2v6z";
const COPY_PATH: &str = "M16 1H4c-1.1 0-2 .9-2 2v14h2V3h12V1zm3 4H8c-1.1 0-2 .9-2 2v14c0 1.1.9 2 \
                         2 2h11c1.1 0 2-.9 2-2V7c0-1.1-.9-2-2-2zm0 16H8V7h11v14z";
const OPEN_PATH: &str = "M19 19H5V5h7V3H5c-1.11 0-2 .9-2 2v14c0 1.1.89 2 2 2h14c1.1 0 2-.9 \
                         2-2v-7h-2v7zM14 3v2h3.59l-9.83 9.83 1.41 1.41L19 6.41V10h2V3h-7z";

fn button(tag: u32, label: &str, path: &str, active: bool) -> PanelButton {
   PanelButton {
      tag,
      label: label.to_owned(),
      icon: icon(path),
      active,
   }
}

/// How far into the track playback is, from the activity's timestamps when
/// it has them and from the player's report otherwise.
fn elapsed(track: &Track, player: Option<&Player>) -> Option<(u64, u64)> {
   if let Some(player) = player {
      let span = player
         .duration
         .filter(|span| *span > 0)
         .or_else(|| (track.end > track.start).then_some(track.end - track.start));
      if let (Some(at), Some(span)) = (player.position, span) {
         let at = if player.is_playing {
            at.saturating_add(now().saturating_sub(player.observed_at))
         } else {
            at
         };
         return Some((at.min(span), span));
      }
      if !player.is_playing {
         return None;
      }
   }
   if track.end > track.start {
      let span = track.end - track.start;
      Some((now().saturating_sub(track.start).min(span), span))
   } else {
      let span = player
         .and_then(|player| player.duration)
         .filter(|span| *span > 0)?;
      player.and_then(|player| player.position.map(|at| (at.min(span), span)))
   }
}

/// Whether the activity ended and the current player has also reached the
/// end of its item. The activity timestamps may be stale after a paused track
/// resumes, so a live player answer takes precedence.
fn expired(track: &Track, player: Option<&Player>) -> bool {
   if track.end <= track.start || now() < track.end {
      return false;
   }
   match player {
      Some(player) if !player.is_playing => false,
      Some(player) => {
         match (
            player.position,
            player.duration.filter(|duration| *duration > 0),
         ) {
            (Some(position), Some(duration)) => {
               position.saturating_add(now().saturating_sub(player.observed_at)) >= duration
            },
            _ => false,
         }
      },
      None => true,
   }
}

fn drawn(
   track: &Track,
   player: Option<&Player>,
   image: Option<&str>,
   cover_expanded: bool,
   ui_epoch: u64,
) -> Panel {
   let progress = elapsed(track, player).map(|(at, span)| {
      PanelProgress {
         value:    at as f32 / span as f32,
         start:    format(at),
         end:      format(span),
         seek_tag: player.is_some().then_some(action_tag(SEEK_BAR, ui_epoch)),
      }
   });
   let artists = truncate(&track.artists, 30);
   let album = track.album.as_deref().map(|album| truncate(album, 30));
   let subtitle = album.map_or_else(
      || artists.clone(),
      |album| {
         if artists.is_empty() {
            album
         } else {
            format!("{artists}\n{album}")
         }
      },
   );
   let mut buttons = Vec::new();
   if let Some(player) = player {
      buttons.push(button(
         action_tag(SHUFFLE, ui_epoch),
         if player.shuffle {
            "Shuffle on"
         } else {
            "Shuffle off"
         },
         SHUFFLE_PATH,
         player.shuffle,
      ));
      buttons.push(button(
         action_tag(PREVIOUS, ui_epoch),
         "Previous",
         PREVIOUS_PATH,
         false,
      ));
      buttons.push(if player.is_playing {
         button(action_tag(PLAY_PAUSE, ui_epoch), "Pause", PAUSE_PATH, false)
      } else {
         button(action_tag(PLAY_PAUSE, ui_epoch), "Play", PLAY_PATH, false)
      });
      buttons.push(button(action_tag(NEXT, ui_epoch), "Next", NEXT_PATH, false));
      let (label, active, icon_svg) = match player.repeat {
         spotify::RepeatState::Off => ("Repeat off", false, icon(REPEAT_PATH)),
         spotify::RepeatState::Context => ("Repeat all", true, icon(REPEAT_PATH)),
         spotify::RepeatState::Track => ("Repeat one", true, repeat_one_icon()),
      };
      buttons.push(PanelButton {
         tag: action_tag(REPEAT, ui_epoch),
         label: label.to_owned(),
         icon: icon_svg,
         active,
      });
      buttons.push(button(
         action_tag(OPEN_MENU, ui_epoch),
         "Seek and volume",
         TUNE_PATH,
         false,
      ));
   }
   if track.link.is_some() {
      buttons.push(button(
         action_tag(COPY_LINK, ui_epoch),
         "Copy track link",
         COPY_PATH,
         false,
      ));
      buttons.push(button(
         action_tag(OPEN_LINK, ui_epoch),
         "Open in Spotify",
         OPEN_PATH,
         false,
      ));
   }
   Panel {
      image: image.map(ToOwned::to_owned),
      image_expanded: cover_expanded,
      image_tag: image
         .is_some()
         .then_some(action_tag(IMAGE_TOGGLE, ui_epoch)),
      menu_tag: player.is_some().then_some(action_tag(OPEN_MENU, ui_epoch)),
      title: truncate(&track.title, 28),
      title_tag: track
         .link
         .is_some()
         .then_some(action_tag(OPEN_LINK, ui_epoch)),
      subtitle,
      progress,
      buttons,
   }
}

/// The track link for a presence `sync_id`, or none when it is not a
/// Spotify id, so a link this plugin builds always opens a track page.
fn track_link(id: &str) -> Option<String> {
   valid_id(id).then(|| format!("https://open.spotify.com/track/{id}"))
}

fn valid_id(id: &str) -> bool {
   id.len() == 22 && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn id_of(value: &JsonValue, key: &str) -> Option<String> {
   value
      .get(key)
      .and_then(|text| text.text())
      .filter(|text| valid_id(text))
}

fn track_from_activity(activity: &JsonValue) -> Option<Track> {
   let name = activity.get("name").and_then(|name| name.text());
   let kind = activity.get("type").and_then(|kind| kind.unsigned());
   if name.as_deref() != Some("Spotify") || kind != Some(2) {
      return None;
   }
   let timestamps = activity.get("timestamps");
   let metadata = activity.get("metadata");
   let track_id = activity
      .get("sync_id")
      .and_then(|id| id.text())
      .filter(|id| valid_id(id));
   Some(Track {
      title: activity.get("details").and_then(|details| details.text())?,
      artists: activity
         .get("state")
         .and_then(|state| state.text())
         .unwrap_or_default(),
      album: metadata
         .as_ref()
         .and_then(|meta| meta.get("album_name"))
         .and_then(|name| name.text())
         .filter(|name| !name.is_empty()),
      album_id: metadata.as_ref().and_then(|meta| id_of(meta, "album_id")),
      artist_id: metadata.as_ref().and_then(|meta| {
         meta.get("artist_ids").and_then(|ids| {
            ids.items()
               .into_iter()
               .find_map(|id| id.text().filter(|text| valid_id(text)))
         })
      }),
      link: track_id.as_ref().and_then(|id| track_link(id)),
      track_id,
      start: timestamps
         .as_ref()
         .and_then(|stamps| stamps.get("start"))
         .and_then(|start| start.unsigned())
         .unwrap_or(0),
      end: timestamps
         .and_then(|stamps| stamps.get("end"))
         .and_then(|end| end.unsigned())
         .unwrap_or(0),
   })
}

fn track_from_activities(activities: &JsonValue) -> Option<Track> {
   activities
      .items()
      .into_iter()
      .find_map(|activity| track_from_activity(&activity))
}

fn track_from_sessions(sessions: &JsonValue) -> Option<Track> {
   sessions.items().into_iter().find_map(|session| {
      session
         .get("activities")
         .and_then(|activities| track_from_activities(&activities))
   })
}

/// The initial sessions in `READY` include the activity if a track was
/// already playing when this plugin connected.
fn track_from_ready(json: &JsonValue) -> Option<Track> {
   track_from_sessions(&json.get("sessions")?)
}

/// Phoenix builds may send `SESSIONS_REPLACE` as either the session list or
/// an object containing it. The subscription is optional on older builds.
fn track_from_sessions_replace(json: &JsonValue) -> Option<Track> {
   json.get("sessions").map_or_else(
      || track_from_sessions(json),
      |sessions| track_from_sessions(&sessions),
   )
}

/// Why Spotify would not do what a button asked, in words for a toast.
fn refused(error: spotify::SpotifyError) -> &'static str {
   match error {
      spotify::SpotifyError::Unavailable => "Spotify controls are unavailable",
      spotify::SpotifyError::NoDevice => "No Spotify device is playing",
      spotify::SpotifyError::PremiumRequired => "Spotify needs Premium for playback controls",
      spotify::SpotifyError::Failed => "Spotify didn't answer",
   }
}

/// A refresh newer than the answer supersedes it, so stale data is not
/// folded into the panel.
async fn refresh_player(expected_epoch: u64) -> Option<PlayerRefresh> {
   let (expected_ui_epoch, player_request) = STATE.with_borrow_mut(|state| {
      if state.epoch != expected_epoch {
         return None;
      }
      state.player_request = state.player_request.wrapping_add(1);
      Some((state.ui_epoch, state.player_request))
   })?;
   let state = match spotify::state().await {
      Ok(state) => state,
      Err(err) => {
         let has_player = STATE.with_borrow_mut(|state| {
            if state.epoch != expected_epoch || state.ui_epoch != expected_ui_epoch {
               return None;
            }
            if state.player_request != player_request {
               return Some(PlayerRefresh::Superseded(state.player.is_some()));
            }
            if matches!(err, spotify::SpotifyError::Failed) {
               state.poll_failures = state.poll_failures.saturating_add(1);
               if state.poll_failures >= 3 {
                  state.player = None;
               }
            } else {
               state.poll_failures = 0;
               state.player = None;
            }
            if state.player.is_none() && state.dialog.take().is_some() {
               state.ui_epoch = state.ui_epoch.wrapping_add(1);
               cancel_sliders(state);
            }
            Some(PlayerRefresh::Current(state.player.is_some()))
         });
         let has_player = has_player?;
         redraw();
         return Some(has_player);
      },
   };
   let has_player = STATE.with_borrow_mut(|held| {
      if held.epoch != expected_epoch || held.ui_epoch != expected_ui_epoch {
         return None;
      }
      if held.player_request != player_request {
         return Some(PlayerRefresh::Superseded(held.player.is_some()));
      }
      held.poll_failures = 0;
      let player_track_id = if state.item_type.as_deref() == Some("track") {
         state.track_id.as_deref().filter(|id| valid_id(id))
      } else {
         None
      };
      let item_changed = held.track.as_ref().is_some_and(|track| {
         if let Some(id) = player_track_id {
            track.track_id.as_deref() != Some(id)
         } else {
            state.item_type.is_some()
               && (track.title != state.title
                  || !state.artists.is_empty() && track.artists != state.artists)
         }
      });
      if item_changed {
         held.ui_epoch = held.ui_epoch.wrapping_add(1);
         held.cover_expanded = false;
         held.dialog = None;
         held.image = None;
         held.paused_since = None;
         if let Some(track) = &mut held.track {
            track.title.clear();
            track.artists.clear();
            track.album = None;
            track.album_id = None;
            track.track_id = None;
            track.link = None;
            track.start = 0;
            track.end = 0;
         }
         cancel_sliders(held);
      }
      if state.is_playing {
         held.paused_since = None;
      } else {
         held.paused_since.get_or_insert_with(now);
      }
      if let Some(track) = &mut held.track {
         if !state.title.is_empty() {
            track.title.clone_from(&state.title);
         }
         if !state.artists.is_empty() {
            track.artists.clone_from(&state.artists);
         }
         if state.album_name.is_some() {
            track.album.clone_from(&state.album_name);
         }
         if state.album_id.is_some() {
            track.album_id.clone_from(&state.album_id);
         }
         match state.item_type.as_deref() {
            Some("track") => {
               if let Some(id) = &state.track_id
                  && valid_id(id)
               {
                  track.track_id = Some(id.clone());
                  track.link = track_link(id);
               } else {
                  track.track_id = None;
                  track.link = None;
               }
            },
            Some(_) => {
               track.track_id = None;
               track.link = None;
            },
            None => {},
         }
      }
      if let Some(url) = state
         .image_url
         .filter(|url| url.starts_with("https://i.scdn.co/"))
      {
         held.image = Some(url);
      }
      held.player = Some(Player {
         is_playing:  state.is_playing,
         shuffle:     state.shuffle,
         repeat:      state.repeat,
         volume:      state.volume_percent,
         position:    state.progress_ms,
         duration:    state.duration_ms,
         device:      state.device_name,
         observed_at: now(),
      });
      Some(PlayerRefresh::Current(true))
   });
   let has_player = has_player?;
   redraw();
   Some(has_player)
}

const PAUSE_HIDE_MS: u64 = 300_000;

fn pause_timed_out(paused_since: Option<u64>) -> bool {
   paused_since.is_some_and(|since| now().saturating_sub(since) >= PAUSE_HIDE_MS)
}

/// The panel as it should draw now, for the track it is showing.
fn redraw() {
   STATE.with_borrow(|state| {
      if let Some(panel) = &state.panel {
         if let Some(track) = &state.track
            && !pause_timed_out(state.paused_since)
         {
            panel.update(Some(&drawn(
               track,
               state.player.as_ref(),
               state.image.as_deref(),
               state.cover_expanded,
               state.ui_epoch,
            )));
         } else {
            panel.update(None);
         }
      }
   });
}

/// Cover art for a track id from Spotify's public sample page, which needs
/// no sign-in. Only Spotify's own picture host is taken.
async fn cover(id: &str) -> Option<String> {
   let target = format!("https://open.spotify.com/track/{id}");
   let encoded = target.replace(':', "%3A").replace('/', "%2F");
   let response = fetch(HttpRequest {
      method:  HttpMethod::Get,
      url:     format!("https://open.spotify.com/oembed?url={encoded}"),
      headers: Vec::new(),
      body:    None,
   })
   .await
   .ok()?;
   if response.status != 200 {
      return None;
   }
   let text = String::from_utf8(response.body).ok()?;
   JsonValue::parse(&text)?
      .get("thumbnail_url")?
      .text()
      .filter(|url| url.starts_with("https://i.scdn.co/"))
}

/// Whether `track` is the same song already showing (ignoring drifting activity
/// timestamps).
fn same_track(shown: &Track, track: &Track) -> bool {
   match (&shown.track_id, &track.track_id) {
      (Some(a), Some(b)) => a == b,
      (None, None) => shown.title == track.title && shown.artists == track.artists,
      _ => false,
   }
}

/// Replace the displayed activity. Start one clock loop only when the track
/// changes, so repeated session updates do not accumulate redraw loops or reset
/// expanded cover state when timestamps shift on pause/seek.
fn update_track(track: Option<Track>) -> Option<(Track, u64)> {
   STATE.with_borrow_mut(|state| {
      if let (Some(shown), Some(incoming)) = (&mut state.track, &track)
         && same_track(shown, incoming)
      {
         shown.start = incoming.start;
         shown.end = incoming.end;
         return None;
      }
      if state.track.is_none() && track.is_none() {
         return None;
      }
      state.epoch += 1;
      state.ui_epoch = state.ui_epoch.wrapping_add(1);
      cancel_sliders(state);
      state.track = track;
      state.player = None;
      state.image = None;
      state.cover_expanded = false;
      state.paused_since = None;
      state.poll_failures = 0;
      state.dialog = None;
      if let Some(panel) = &state.panel {
         if let Some(track) = &state.track {
            panel.update(Some(&drawn(track, None, None, false, state.ui_epoch)));
         } else {
            panel.update(None);
         }
      }
      state.track.clone().map(|track| (track, state.epoch))
   })
}

/// The epoch of the track now showing, for a redraw loop to watch.
fn epoch() -> u64 {
   STATE.with_borrow(|state| state.epoch)
}

/// Runs one transport control, refreshes the panel from the player's answer,
/// and says why Spotify refused, when it did.
async fn control(
   expected_epoch: u64,
   ui_epoch: u64,
   run: impl Future<Output = Result<(), spotify::SpotifyError>>,
) {
   if !action_is_current(expected_epoch, ui_epoch) {
      return;
   }
   match run.await {
      Ok(()) => {
         let _ = refresh_player(expected_epoch).await;
      },
      Err(error) if action_is_current(expected_epoch, ui_epoch) => toast(refused(error)),
      Err(_) => {},
   }
}

/// Seconds into the track the panel is showing, for Previous.
fn position_ms() -> u64 {
   STATE.with_borrow(|state| {
      state.track.as_ref().map_or(0, |track| {
         elapsed(track, state.player.as_ref()).map_or(0, |(at, _)| at)
      })
   })
}

/// The link an open button takes, as a page or as a `spotify:` link.
fn open_target(track: &Track) -> Option<String> {
   let id = track.track_id.as_ref()?;
   if Options::load().spotify_uris {
      Some(format!("spotify:track:{id}"))
   } else {
      track.link.clone()
   }
}

fn text_node(value: String, style: TextStyle) -> Result<Node, UiError> {
   Node::create(
      DIALOG_TEXT,
      &Component::Text(Text {
         value,
         style,
         color: None,
      }),
   )
}

fn stack(gap: Space) -> Stack {
   Stack {
      gap,
      align: Align::Stretch,
      wrap: false,
   }
}

/// The seek and volume dialog: the cover large, the track's names, a slider
/// to move within it, one for volume, and the track's links. Sliders a
/// build cannot draw are left out rather than drawn dead.
async fn open_controls(expected_epoch: u64, expected_ui_epoch: u64) -> Result<(), UiError> {
   match refresh_player(expected_epoch).await {
      Some(PlayerRefresh::Current(true)) => {},
      Some(PlayerRefresh::Current(false)) => {
         toast(refused(spotify::SpotifyError::Unavailable));
         return Ok(());
      },
      Some(PlayerRefresh::Superseded(_)) => {
         // A poll superseded our refresh; try once more for fresh state
         // rather than dropping the menu-open intent.
         match refresh_player(expected_epoch).await {
            Some(PlayerRefresh::Current(true)) => {},
            Some(PlayerRefresh::Current(false)) => {
               toast(refused(spotify::SpotifyError::Unavailable));
               return Ok(());
            },
            _ => return Ok(()),
         }
      },
      None => return Ok(()),
   }
   let (track, player, image, ui_epoch) = STATE.with_borrow(|state| {
      (
         state.track.clone(),
         state.player.clone(),
         state.image.clone(),
         state.ui_epoch,
      )
   });
   if ui_epoch != expected_ui_epoch || current_user() != STATE.with_borrow(|state| state.me) {
      return Ok(());
   }
   let (Some(track), Some(player)) = (track, player) else {
      return Ok(());
   };
   let dialog_epoch = STATE.with_borrow_mut(|state| {
      state.dialog_counter = state.dialog_counter.wrapping_add(1).max(1);
      state.dialog_counter
   });
   let root = Node::create(
      action_tag(DIALOG_TEXT, dialog_epoch),
      &Component::Column(stack(Space::Sm)),
   )?;
   if let Some(url) = &image {
      let cover = Node::create(
         DIALOG_TEXT,
         &Component::Image(Image {
            url:    url.clone(),
            width:  288,
            height: 288,
         }),
      )?;
      root.insert(&cover, None);
   }
   root.insert(&text_node(track.title.clone(), TextStyle::Heading)?, None);
   if !track.artists.is_empty() {
      root.insert(&text_node(track.artists.clone(), TextStyle::Body)?, None);
   }
   if let Some(album) = &track.album {
      root.insert(&text_node(album.clone(), TextStyle::Muted)?, None);
   }
   let (at, span) = elapsed(&track, Some(&player)).unwrap_or_default();
   let status = text_node(
      format!("{} / {}", format(at), format(span)),
      TextStyle::Muted,
   )?;
   root.insert(&status, None);

   let seek = (span > 0)
      .then(|| {
         Node::create_slider(action_tag(SEEK_SLIDER, dialog_epoch), &Slider {
            min:   0.0,
            max:   span as f32,
            step:  1000.0,
            value: at as f32,
            marks: Vec::new(),
         })
         .ok()
      })
      .flatten();
   if let Some(slider) = &seek {
      root.insert(&text_node("Seek".to_owned(), TextStyle::Label)?, None);
      root.insert(slider, None);
   }
   let volume = player.volume.and_then(|percent| {
      Node::create_slider(action_tag(VOLUME_SLIDER, dialog_epoch), &Slider {
         min:   0.0,
         max:   100.0,
         step:  1.0,
         value: percent as f32,
         marks: Vec::new(),
      })
      .ok()
   });
   if let Some(slider) = &volume {
      root.insert(&text_node("Volume".to_owned(), TextStyle::Label)?, None);
      root.insert(slider, None);
   }

   let footer = Node::create(DIALOG_TEXT, &Component::Row(stack(Space::Sm)))?;
   if track.link.is_some() {
      for (action, label) in [
         (DIALOG_COPY, "Copy track link"),
         (DIALOG_OPEN, "Open in Spotify"),
      ] {
         let button = Node::create(
            action_tag(action, dialog_epoch),
            &Component::Button(Button {
               label:    label.to_owned(),
               icon:     None,
               style:    ButtonStyle::Secondary,
               active:   false,
               disabled: false,
            }),
         )?;
         footer.insert(&button, None);
      }
   }
   let mounted = open_dialog(
      &Dialog {
         title:    "Spotify".to_owned(),
         subtitle: player.device.clone(),
         size:     DialogSize::Medium,
      },
      &root,
      Some(&footer),
   )?;
   let user = current_user();
   let mut pending = Some((mounted, status));
   let installed = STATE.with_borrow_mut(|state| {
      if state.dialog_counter != dialog_epoch
         || state.epoch != expected_epoch
         || state.ui_epoch != ui_epoch
         || state.me != user
      {
         return false;
      }
      let Some((mounted, status)) = pending.take() else {
         return false;
      };
      state.dialog_epoch = dialog_epoch;
      cancel_sliders(state);
      state.dialog = Some(Controls {
         _mounted: mounted,
         status,
      });
      true
   });
   drop(pending);
   if !installed {
      return Ok(());
   }
   Ok(())
}

enum SliderAction {
   SeekNow(u64),
   SeekAfter(u32, u64),
   VolumeNow(u32),
   VolumeAfter(u32, u64),
}

fn queue_seek(ui_epoch: u64, at: u64) -> Option<SliderAction> {
   let current = now();
   STATE.with_borrow_mut(|state| {
      if state.ui_epoch != ui_epoch || state.dialog.is_none() {
         return None;
      }
      let elapsed = current.saturating_sub(state.last_seek);
      if elapsed >= 1000 {
         state.last_seek = current;
         state.pending_seek = None;
         state.seek_flush = None;
         return Some(SliderAction::SeekNow(at));
      }
      state.pending_seek = Some(at);
      if state.seek_flush.is_some() {
         return None;
      }
      state.slider_serial = state.slider_serial.wrapping_add(1).max(1);
      let id = state.slider_serial;
      state.seek_flush = Some(id);
      Some(SliderAction::SeekAfter(
         u32::try_from(1000 - elapsed).unwrap_or(1000),
         id,
      ))
   })
}

fn queue_volume(ui_epoch: u64, percent: u32) -> Option<SliderAction> {
   let current = now();
   STATE.with_borrow_mut(|state| {
      if state.ui_epoch != ui_epoch || state.dialog.is_none() {
         return None;
      }
      let elapsed = current.saturating_sub(state.last_volume);
      if elapsed >= 1000 {
         state.last_volume = current;
         state.pending_volume = None;
         state.volume_flush = None;
         return Some(SliderAction::VolumeNow(percent));
      }
      state.pending_volume = Some(percent);
      if state.volume_flush.is_some() {
         return None;
      }
      state.slider_serial = state.slider_serial.wrapping_add(1).max(1);
      let id = state.slider_serial;
      state.volume_flush = Some(id);
      Some(SliderAction::VolumeAfter(
         u32::try_from(1000 - elapsed).unwrap_or(1000),
         id,
      ))
   })
}

fn flush_seek(ui_epoch: u64, id: u64) -> Option<u64> {
   STATE.with_borrow_mut(|state| {
      if state.ui_epoch != ui_epoch || state.dialog.is_none() || state.seek_flush != Some(id) {
         return None;
      }
      state.seek_flush = None;
      let at = state.pending_seek.take()?;
      state.last_seek = now();
      Some(at)
   })
}

fn flush_volume(ui_epoch: u64, id: u64) -> Option<u32> {
   STATE.with_borrow_mut(|state| {
      if state.ui_epoch != ui_epoch || state.dialog.is_none() || state.volume_flush != Some(id) {
         return None;
      }
      state.volume_flush = None;
      let percent = state.pending_volume.take()?;
      state.last_volume = now();
      Some(percent)
   })
}

async fn send_seek(at: u64, expected_epoch: u64, ui_epoch: u64) {
   if !action_is_current(expected_epoch, ui_epoch) {
      return;
   }
   match spotify::seek(at).await {
      Ok(()) => {
         let _ = refresh_player(expected_epoch).await;
      },
      Err(error) if action_is_current(expected_epoch, ui_epoch) => toast(refused(error)),
      Err(_) => {},
   }
}

async fn send_volume(percent: u32, expected_epoch: u64, ui_epoch: u64) {
   if !action_is_current(expected_epoch, ui_epoch) {
      return;
   }
   match spotify::set_volume(percent).await {
      Ok(()) => {
         let _ = refresh_player(expected_epoch).await;
      },
      Err(error) if action_is_current(expected_epoch, ui_epoch) => toast(refused(error)),
      Err(_) => {},
   }
}

async fn slider_seek(at: u64, expected_epoch: u64, ui_epoch: u64) {
   match queue_seek(ui_epoch, at) {
      Some(SliderAction::SeekNow(at)) => send_seek(at, expected_epoch, ui_epoch).await,
      Some(SliderAction::SeekAfter(wait, id)) => {
         sleep(wait).await;
         if let Some(at) = flush_seek(ui_epoch, id) {
            send_seek(at, expected_epoch, ui_epoch).await;
         }
      },
      _ => {},
   }
}

async fn slider_volume(percent: u32, expected_epoch: u64, ui_epoch: u64) {
   match queue_volume(ui_epoch, percent) {
      Some(SliderAction::VolumeNow(percent)) => {
         send_volume(percent, expected_epoch, ui_epoch).await;
      },
      Some(SliderAction::VolumeAfter(wait, id)) => {
         sleep(wait).await;
         if let Some(percent) = flush_volume(ui_epoch, id) {
            send_volume(percent, expected_epoch, ui_epoch).await;
         }
      },
      _ => {},
   }
}

struct SpotifyNowPlaying;

#[sunbird_sdk::plugin(
   platform: "desktop",
   settings: Options,
   grants: [gateway, http, spotify],
   description: "Shows your Spotify track above the account row, with cover art and \
                 playback controls (Desktop)",
   version: "0.2.0",
   author: "eequaled",
)]
impl Plugin for SpotifyNowPlaying {
   async fn init() -> Result<(), String> {
      let all = Filter {
         channel: None,
         guild:   None,
         author:  None,
      };
      let panel = add_user_panel(None)?;
      let mut hooks = vec![subscribe(0, Event::Ready.name(), all)?];
      match subscribe(0, "SESSIONS_REPLACE", all) {
         Ok(sessions) => hooks.push(sessions),
         Err(err) => {
            write(
               Level::Warn,
               &format!(
                  "spotify-now-playing: no SESSIONS_REPLACE hook ({}), playback changes may go \
                   stale",
                  err.name()
               ),
            )
         },
      }
      STATE.with_borrow_mut(|state| {
         state.hooks = hooks;
         state.panel = Some(panel);
         state.me = current_user();
      });
      Ok(())
   }

   async fn account_switched(user: u64) {
      STATE.with_borrow_mut(|state| {
         state.epoch += 1;
         state.ui_epoch = state.ui_epoch.wrapping_add(1);
         cancel_sliders(state);
         state.me = Some(user);
         state.track = None;
         state.player = None;
         state.image = None;
         state.cover_expanded = false;
         state.paused_since = None;
         state.poll_failures = 0;
         state.dialog = None;
         if let Some(panel) = &state.panel {
            panel.update(None);
         }
      });
   }

   async fn gateway_event(_tag: u32, payload: &Payload) {
      let json = payload.json();
      let event = payload.event();
      let track = if event == Event::Ready.name() {
         let me = json
            .get("user")
            .and_then(|user| user.get("id"))
            .and_then(|id| id.unsigned())
            .or_else(current_user);
         STATE.with_borrow_mut(|state| {
            if me != state.me {
               state.epoch += 1;
               state.ui_epoch = state.ui_epoch.wrapping_add(1);
               cancel_sliders(state);
               state.track = None;
               state.player = None;
               state.image = None;
               state.cover_expanded = false;
               state.paused_since = None;
               state.poll_failures = 0;
               state.dialog = None;
               if let Some(panel) = &state.panel {
                  panel.update(None);
               }
            }
            state.me = me;
         });
         track_from_ready(&json)
      } else if event == "SESSIONS_REPLACE" {
         let next = track_from_sessions_replace(&json);
         if next.is_none()
            && let Some(expected_epoch) =
               STATE.with_borrow(|state| state.track.is_some().then_some(state.epoch))
         {
            match refresh_player(expected_epoch).await {
               Some(PlayerRefresh::Current(true) | PlayerRefresh::Superseded(true)) => return,
               Some(PlayerRefresh::Current(false)) => {},
               Some(PlayerRefresh::Superseded(false)) => return,
               None => return,
            }
         }
         next
      } else {
         return;
      };

      let Some((track, shown_epoch)) = update_track(track) else {
         return;
      };
      // Fold in what the player knows, and cover art it did not name.
      let Some(_) = refresh_player(shown_epoch).await else {
         return;
      };
      if let Some(id) = track.track_id.clone()
         && STATE.with_borrow(|state| state.epoch == shown_epoch && state.image.is_none())
         && let Some(url) = cover(&id).await
      {
         STATE.with_borrow_mut(|state| {
            if state.epoch == shown_epoch
               && state.image.is_none()
               && state
                  .track
                  .as_ref()
                  .is_some_and(|shown| shown.track_id.as_deref() == Some(&id))
            {
               state.image = Some(url);
            }
         });
      }
      if epoch() != shown_epoch {
         return;
      }
      redraw();

      // One loop per track: redraw each second so progress moves, and ask
      // the player again every ten seconds so its switches stay honest.
      let mut ticks = 0_u32;
      loop {
         let live = STATE.with_borrow(|state| state.epoch == shown_epoch && state.track.is_some());
         if !live {
            break;
         }
         let has_expired = STATE.with_borrow(|state| {
            pause_timed_out(state.paused_since)
               || state
                  .track
                  .as_ref()
                  .is_some_and(|track| expired(track, state.player.as_ref()))
         });
         if has_expired {
            STATE.with_borrow_mut(|state| {
               if state.epoch == shown_epoch {
                  state.epoch += 1;
                  state.ui_epoch = state.ui_epoch.wrapping_add(1);
                  cancel_sliders(state);
                  state.track = None;
                  state.player = None;
                  state.image = None;
                  state.cover_expanded = false;
                  state.paused_since = None;
                  state.poll_failures = 0;
                  state.dialog = None;
                  if let Some(panel) = &state.panel {
                     panel.update(None);
                  }
               }
            });
            break;
         }
         let wait = 1000 - now() % 1000;
         sleep(u32::try_from(wait).unwrap_or(1000)).await;
         if epoch() != shown_epoch {
            break;
         }
         ticks += 1;
         if ticks % 10 == 0 && refresh_player(shown_epoch).await.is_none() {
            break;
         }
         if epoch() != shown_epoch {
            break;
         }
         redraw();
      }
   }

   async fn ui_event(tag: u32, event: ui_handler::Event, _place: Place) {
      if matches!(&event, ui_handler::Event::Dismissed) {
         let user = current_user();
         STATE.with_borrow_mut(|state| {
            if tag & ACTION_MASK != DIALOG_TEXT
               || tag >> ACTION_BITS != (state.dialog_epoch & UI_GENERATION_MASK) as u32
               || state.me != user
               || state.dialog.is_none()
            {
               return;
            }
            state.dialog = None;
            cancel_sliders(state);
         });
         return;
      }
      let context = if dialog_action(tag) {
         dialog_context(tag)
      } else {
         action_context(tag)
      };
      let Some((tag, expected_epoch, ui_epoch)) = context else {
         return;
      };
      match (tag, event) {
         (COPY_LINK | DIALOG_COPY, ui_handler::Event::Press) => {
            if let Some(link) =
               STATE.with_borrow(|state| state.track.as_ref().and_then(|track| track.link.clone()))
            {
               copy(&link);
               toast("Spotify link copied");
            }
         },
         (OPEN_LINK | DIALOG_OPEN, ui_handler::Event::Press) => {
            let target = STATE.with_borrow(|state| state.track.as_ref().and_then(open_target));
            match target {
               Some(url) => {
                  if open_url(&url).is_err() {
                     toast("Couldn't open Spotify");
                  }
               },
               None => toast("Spotify controls are unavailable"),
            }
         },
         (IMAGE_TOGGLE, ui_handler::Event::Press) => {
            if !action_is_current(expected_epoch, ui_epoch) {
               return;
            }
            STATE.with_borrow_mut(|state| {
               state.cover_expanded = !state.cover_expanded;
            });
            redraw();
         },
         (OPEN_MENU, ui_handler::Event::Press) => {
            if let Err(err) = open_controls(expected_epoch, ui_epoch).await {
               toast(&format!("no controls here: {}", err.name()));
            }
         },
         (SEEK_BAR, ui_handler::Event::Input(value)) => {
            let Ok(frac) = value.parse::<f64>() else {
               return;
            };
            let span = STATE.with_borrow(|state| {
               state.track.as_ref().map_or(0, |track| {
                  elapsed(track, state.player.as_ref()).map_or(0, |(_, span)| span)
               })
            });
            if span == 0 {
               return;
            }
            let ms = (frac.clamp(0.0, 1.0) * span as f64).round() as u64;
            if !action_is_current(expected_epoch, ui_epoch) {
               return;
            }
            match spotify::seek(ms).await {
               Ok(()) => {
                  let _ = refresh_player(expected_epoch).await;
               },
               Err(error) if action_is_current(expected_epoch, ui_epoch) => {
                  toast(refused(error));
               },
               Err(_) => {},
            }
         },
         (SHUFFLE, ui_handler::Event::Press) => {
            let Some(on) =
               STATE.with_borrow(|state| state.player.as_ref().map(|player| !player.shuffle))
            else {
               return;
            };
            control(expected_epoch, ui_epoch, spotify::set_shuffle(on)).await;
         },
         (PREVIOUS, ui_handler::Event::Press) => {
            if Options::load().restart_on_previous && position_ms() > 3000 {
               control(expected_epoch, ui_epoch, spotify::seek(0)).await;
            } else {
               control(expected_epoch, ui_epoch, spotify::previous()).await;
            }
         },
         (PLAY_PAUSE, ui_handler::Event::Press) => {
            let playing = STATE.with_borrow(|state| {
               state
                  .player
                  .as_ref()
                  .is_some_and(|player| player.is_playing)
            });
            if playing {
               control(expected_epoch, ui_epoch, spotify::pause()).await;
            } else {
               control(expected_epoch, ui_epoch, spotify::play()).await;
            }
         },
         (NEXT, ui_handler::Event::Press) => {
            control(expected_epoch, ui_epoch, spotify::next()).await;
         },
         (REPEAT, ui_handler::Event::Press) => {
            let Some(next) = STATE.with_borrow(|state| {
               state.player.as_ref().map(|player| {
                  match player.repeat {
                     spotify::RepeatState::Off => spotify::RepeatState::Context,
                     spotify::RepeatState::Context => spotify::RepeatState::Track,
                     spotify::RepeatState::Track => spotify::RepeatState::Off,
                  }
               })
            }) else {
               return;
            };
            control(expected_epoch, ui_epoch, spotify::set_repeat(next)).await;
         },
         (SEEK_SLIDER, ui_handler::Event::Input(value)) => {
            let Ok(at) = value.parse::<f64>() else {
               return;
            };
            let (_, span) = STATE.with_borrow(|state| {
               state.track.as_ref().map_or((0, 0), |track| {
                  elapsed(track, state.player.as_ref()).unwrap_or_default()
               })
            });
            let at = at.clamp(0.0, span as f64).round() as u64;
            STATE.with_borrow(|state| {
               if let Some(dialog) = &state.dialog {
                  let _ = dialog.status.update(&Component::Text(Text {
                     value: format!("{} / {}", format(at), format(span)),
                     style: TextStyle::Muted,
                     color: None,
                  }));
               }
            });
            if span > 0 {
               slider_seek(at, expected_epoch, ui_epoch).await;
            }
         },
         (VOLUME_SLIDER, ui_handler::Event::Input(value)) => {
            let Ok(at) = value.parse::<f64>() else {
               return;
            };
            let percent = at.clamp(0.0, 100.0) as u32;
            slider_volume(percent, expected_epoch, ui_epoch).await;
         },
         _ => {},
      }
   }
}
