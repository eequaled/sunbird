//! Share what Spotify is playing with `/track`, `/album` and `/artist`.
//!
//! Vencord's SpotifyShareCommands, ported: each command sends the link as
//! the user, with what was typed for its optional `message` option ahead of
//! it. What is playing is the signed-in account's own Spotify activity,
//! which READY carries in its sessions and SESSIONS_REPLACE replaces as
//! playback changes, so no presence of anyone else is ever read and no
//! Spotify credential is needed.

use std::cell::RefCell;

use sunbird::plugin::{
   commands::{
      Argument,
      Command,
      Outcome,
      Parameter,
      ParameterKind,
      Value as CommandValue,
      declare,
   },
   gateway::{
      Filter,
      Payload,
      Subscription,
      subscribe,
   },
   host::now,
   json::{
      Kind,
      Value,
   },
   log::{
      Level,
      write,
   },
   types::Place,
};
use sunbird_sdk::Event;

const TRACK: u32 = 1;
const ALBUM: u32 = 2;
const ARTIST: u32 = 3;

/// The SDK names no `SESSIONS_REPLACE`, which replaces the account's
/// sessions (and with them its own activities) as they change.
const SESSIONS_REPLACE: &str = "SESSIONS_REPLACE";

/// The Spotify ids of what is playing, each `None` when the activity
/// carries none this plugin can use, and when the track ends (in
/// milliseconds) when the activity carries it.
#[derive(Clone, Default)]
struct Current {
   track:  Option<String>,
   album:  Option<String>,
   artist: Option<String>,
   end:    Option<u64>,
}

#[derive(Default)]
struct State {
   hooks:    Vec<Subscription>,
   commands: Vec<Command>,
   current:  Option<Current>,
}

thread_local! {
   static STATE: RefCell<State> = RefCell::default();
}

/// A Spotify id, or none when `text` is not one, so a link this plugin
/// builds always opens a Spotify page and never carries anything else.
fn valid_id(text: &str) -> Option<String> {
   let text = text.trim();
   (text.len() == 22 && text.bytes().all(|byte| byte.is_ascii_alphanumeric()))
      .then(|| text.to_owned())
}

/// `key`'s value as a Spotify id.
fn id_of(value: &Value, key: &str) -> Option<String> {
   value
      .get(key)
      .and_then(|text| text.text())
      .and_then(|text| valid_id(&text))
}

/// The first Spotify id in an activity's documented `artist_ids` array.
fn first_artist(value: &Value) -> Option<String> {
   value
      .items()
      .iter()
      .find_map(|artist| artist.text().and_then(|text| valid_id(&text)))
}

/// The album id from the activity's documented `metadata.album_id` field.
fn album_of(activity: &Value) -> Option<String> {
   activity
      .get("metadata")
      .and_then(|metadata| id_of(&metadata, "album_id"))
}

/// The first artist id from the activity's documented `metadata.artist_ids`.
fn artist_id_of(activity: &Value) -> Option<String> {
   activity
      .get("metadata")
      .and_then(|metadata| metadata.get("artist_ids"))
      .and_then(|ids| first_artist(&ids))
}

/// The Spotify activity in `activities`, added up.
fn current_in(activities: &Value) -> Option<Current> {
   let activity = activities.items().into_iter().find(|activity| {
      activity.get("name").and_then(|name| name.text()).as_deref() == Some("Spotify")
         && activity.get("type").and_then(|kind| kind.unsigned()) == Some(2)
   })?;
   Some(Current {
      track:  id_of(&activity, "sync_id"),
      album:  album_of(&activity),
      artist: artist_id_of(&activity),
      end:    activity
         .get("timestamps")
         .and_then(|stamps| stamps.get("end"))
         .and_then(|end| end.unsigned()),
   })
}

/// What is playing in `sessions`, a list of session objects. Visible
/// activities are read before hidden ones, so a session that reports
/// both does not shadow what others see.
fn current_in_sessions(sessions: &[Value]) -> Option<Current> {
   for key in ["activities", "hidden_activities"] {
      for session in sessions {
         if let Some(current) = session.get(key).and_then(|list| current_in(&list)) {
            return Some(current);
         }
      }
   }
   None
}

/// What is playing in a gateway payload: READY's `sessions`,
/// SESSIONS_REPLACE's own list, or either event's activities read
/// directly, whichever shape the build sent.
fn playing_in(json: &Value) -> Option<Current> {
   if json.kind() == Kind::Array {
      return current_in_sessions(&json.items());
   }
   if let Some(sessions) = json.get("sessions") {
      return current_in_sessions(&sessions.items());
   }
   json.get("activities").and_then(|list| current_in(&list))
}

/// Shares what `kind` names of what is playing, ahead of it whatever
/// `prefix` holds, or says why there is nothing to share.
fn share(kind: &str, prefix: Option<&str>) -> Outcome {
   let Some(current) = STATE.with_borrow(|state| state.current.clone()) else {
      return Outcome::Reply("You're not listening to any music.".to_owned());
   };
   // A snapshot READY seeded on a build that sends no SESSIONS_REPLACE
   // goes stale: a track whose end is past is no longer playing. A
   // missing end, from a payload without timestamps, stays shareable.
   if current.end.is_some_and(|end| end <= now()) {
      return Outcome::Reply("You're not listening to any music.".to_owned());
   }
   let Some(track) = current.track else {
      // Local tracks have no Spotify id to build a link from.
      return Outcome::Reply("Failed to find the track on spotify.".to_owned());
   };
   let id = match kind {
      "album" => {
         match current.album {
            Some(id) => id,
            None => return Outcome::Reply("Failed to find the album on spotify.".to_owned()),
         }
      },
      "artist" => {
         match current.artist {
            Some(id) => id,
            None => return Outcome::Reply("Failed to find the artist on spotify.".to_owned()),
         }
      },
      _ => track,
   };
   let link = format!("https://open.spotify.com/{kind}/{id}");
   Outcome::Send(
      match prefix.map(str::trim).filter(|prefix| !prefix.is_empty()) {
         Some(prefix) => format!("{prefix} {link}"),
         None => link,
      },
   )
}

/// `/name`, sharing `kind`, with an optional message to send ahead of
/// the link. A name Discord or another plugin already took loses only
/// that command.
fn command(tag: u32, name: &str, kind: &str) -> Option<Command> {
   declare(
      tag,
      name,
      &format!("Share your current Spotify {kind} in chat"),
      None,
      &[Parameter {
         name:        "message".to_owned(),
         description: "What to say with the link".to_owned(),
         kind:        ParameterKind::Text,
         required:    false,
      }],
   )
   .inspect_err(|err| {
      write(
         Level::Warn,
         &format!("spotify-share-commands: /{name} is unavailable ({err:?})"),
      );
   })
   .ok()
}

struct SpotifyShareCommands;

#[sunbird_sdk::plugin(
   platform: "desktop",
   grants: [gateway],
   description: "Share your current Spotify track, album or artist with /track, /album and /artist",
   version: "0.1.0",
   author: "eequaled",
)]
impl Plugin for SpotifyShareCommands {
   async fn init() -> Result<(), String> {
      let mut hooks = Vec::new();
      for event in [Event::Ready.name(), SESSIONS_REPLACE] {
         let all = Filter {
            channel: None,
            guild:   None,
            author:  None,
         };
         // A build with no SESSIONS_REPLACE still gets READY.
         match subscribe(0, event, all) {
            Ok(hook) => hooks.push(hook),
            Err(err) => {
               write(
                  Level::Warn,
                  &format!(
                     "spotify-share-commands: no {event} hook ({}), what is playing may go stale",
                     err.name()
                  ),
               )
            },
         }
      }
      let commands = [
         command(TRACK, "track", "track"),
         command(ALBUM, "album", "album"),
         command(ARTIST, "artist", "artist"),
      ]
      .into_iter()
      .flatten()
      .collect();
      STATE.with_borrow_mut(|state| {
         state.hooks = hooks;
         state.commands = commands;
         state.current = None;
      });
      Ok(())
   }

   async fn gateway_event(_tag: u32, payload: &Payload) {
      if payload.event() != Event::Ready.name() && payload.event() != SESSIONS_REPLACE {
         return;
      }
      // Each event carries the whole session list, so what is playing
      // is replaced, cleared when no session plays Spotify any more.
      let playing = playing_in(&payload.json());
      STATE.with_borrow_mut(|state| {
         state.current = playing;
      });
   }

   async fn account_switched(_user: u64) {
      // A switch sends no READY, so what is playing belongs to the account
      // that left until a session event names the new one's.
      STATE.with_borrow_mut(|state| state.current = None);
   }

   async fn command_with(tag: u32, arguments: Vec<Argument>, _place: Place) -> Outcome {
      let kind = match tag {
         TRACK => "track",
         ALBUM => "album",
         ARTIST => "artist",
         _ => return Outcome::None,
      };
      let prefix = arguments.into_iter().find_map(|argument| {
         match argument.value {
            CommandValue::Text(text) => Some(text),
            _ => None,
         }
      });
      share(kind, prefix.as_deref())
   }
}
