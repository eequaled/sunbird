//! Shows the Spotify activity Phoenix publishes for the signed-in account.
//!
//! The activity comes from Discord's gateway, so the plugin never sees a
//! Spotify credential. This read-only panel mirrors that published activity;
//! it does not control Spotify playback.

use std::cell::RefCell;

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
   json::Value,
   log::{
      Level,
      write,
   },
   types::Place,
   ui::{
      Panel,
      PanelButton,
      PanelProgress,
      UserPanel,
      add_user_panel,
      copy,
      toast,
   },
};
use sunbird_sdk::Event;

const COPY_LINK: u32 = 1;

/// One Spotify activity, as the panel draws it.
#[derive(Clone, PartialEq, Eq)]
struct Track {
   title:   String,
   artists: String,
   /// The track's `open.spotify.com` page, when its id is one.
   link:    Option<String>,
   start:   u64,
   end:     u64,
}

#[derive(Default)]
struct State {
   hooks: Vec<Subscription>,
   panel: Option<UserPanel>,
   me:    Option<u64>,
   track: Option<Track>,
}

thread_local! {
   static STATE: RefCell<State> = RefCell::default();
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

fn drawn(track: &Track) -> Panel {
   let progress = (track.end > track.start).then(|| {
      let span = track.end - track.start;
      let elapsed = now().saturating_sub(track.start).min(span);
      PanelProgress {
         value: elapsed as f32 / span as f32,
         start: format(elapsed),
         end:   format(span),
      }
   });
   let buttons = track.link.as_ref().map_or_else(Vec::new, |_| {
      vec![PanelButton {
         tag:    COPY_LINK,
         label:  "Copy track link".to_owned(),
         icon:   None,
         active: false,
      }]
   });
   Panel {
      // The presence supplies an asset key, not a ready-to-use image URL.
      // This panel leaves cover art out.
      image: None,
      title: track.title.clone(),
      subtitle: track.artists.clone(),
      progress,
      buttons,
   }
}

/// The track link for a presence `sync_id`, or none when it is not a
/// Spotify id, so a link this plugin builds always opens a track page.
fn track_link(id: &str) -> Option<String> {
   (id.len() == 22 && id.bytes().all(|byte| byte.is_ascii_alphanumeric()))
      .then(|| format!("https://open.spotify.com/track/{id}"))
}

fn track_from_activity(activity: &Value) -> Option<Track> {
   let name = activity.get("name").and_then(|name| name.text());
   let kind = activity.get("type").and_then(|kind| kind.unsigned());
   if name.as_deref() != Some("Spotify") || kind != Some(2) {
      return None;
   }
   let timestamps = activity.get("timestamps");
   Some(Track {
      title:   activity.get("details").and_then(|details| details.text())?,
      artists: activity
         .get("state")
         .and_then(|state| state.text())
         .unwrap_or_default(),
      link:    activity
         .get("sync_id")
         .and_then(|id| id.text())
         .and_then(|id| track_link(&id)),
      start:   timestamps
         .as_ref()
         .and_then(|stamps| stamps.get("start"))
         .and_then(|start| start.unsigned())
         .unwrap_or(0),
      end:     timestamps
         .and_then(|stamps| stamps.get("end"))
         .and_then(|end| end.unsigned())
         .unwrap_or(0),
   })
}

fn track_from_activities(activities: &Value) -> Option<Track> {
   activities
      .items()
      .into_iter()
      .find_map(|activity| track_from_activity(&activity))
}

fn track_from_sessions(sessions: &Value) -> Option<Track> {
   sessions.items().into_iter().find_map(|session| {
      session
         .get("activities")
         .and_then(|activities| track_from_activities(&activities))
   })
}

/// The initial sessions in `READY` include the activity if a track was
/// already playing when this plugin connected.
fn track_from_ready(json: &Value) -> Option<Track> {
   track_from_sessions(&json.get("sessions")?)
}

/// Phoenix builds may send `SESSIONS_REPLACE` as either the session list or
/// an object containing it. The subscription is optional on older builds.
fn track_from_sessions_replace(json: &Value) -> Option<Track> {
   json.get("sessions").map_or_else(
      || track_from_sessions(json),
      |sessions| track_from_sessions(&sessions),
   )
}

/// Replace the displayed activity. Start one clock loop only when the track
/// changes, so repeated session updates do not accumulate redraw loops.
fn update_track(track: Option<Track>) -> Option<Track> {
   STATE.with_borrow_mut(|state| {
      if state.track == track {
         return None;
      }
      state.track = track;
      if let Some(panel) = &state.panel {
         if let Some(track) = &state.track {
            panel.update(Some(&drawn(track)));
         } else {
            panel.update(None);
         }
      }
      state
         .track
         .as_ref()
         .filter(|track| track.end > track.start)
         .cloned()
   })
}

struct SpotifyNowPlaying;

#[sunbird_sdk::plugin(
   platform: "desktop",
   grants: [gateway],
   description: "Shows the Spotify activity in your Discord session, with progress and a copy link (Desktop)",
   version: "0.1.0",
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
               state.track = None;
               if let Some(panel) = &state.panel {
                  panel.update(None);
               }
            }
            state.me = me;
         });
         track_from_ready(&json)
      } else if event == "SESSIONS_REPLACE" {
         track_from_sessions_replace(&json)
      } else {
         return;
      };

      let Some(track) = update_track(track) else {
         return;
      };
      while STATE.with_borrow(|state| state.track.as_ref() == Some(&track)) && now() < track.end {
         let wait = 1000 - now() % 1000;
         sleep(u32::try_from(wait).unwrap_or(1000)).await;
         STATE.with_borrow(|state| {
            if state.track.as_ref() == Some(&track)
               && let Some(panel) = &state.panel
            {
               panel.update(Some(&drawn(&track)));
            }
         });
      }
      STATE.with_borrow_mut(|state| {
         if state.track.as_ref() == Some(&track) && now() >= track.end {
            state.track = None;
            if let Some(panel) = &state.panel {
               panel.update(None);
            }
         }
      });
   }

   async fn ui_event(tag: u32, event: ui_handler::Event, _place: Place) {
      if tag == COPY_LINK
         && matches!(event, ui_handler::Event::Press)
         && let Some(link) =
            STATE.with_borrow(|state| state.track.as_ref().and_then(|track| track.link.clone()))
      {
         copy(&link);
         toast("Spotify link copied");
      }
   }
}
