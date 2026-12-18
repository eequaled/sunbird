use plugin_harness::{
   Change,
   SpotifyRepeat,
   SpotifyState,
   scenario,
};

/// A Spotify id the panel turns into a track link.
const TRACK_ID: &str = "4uLU6hMCjMI75M1A2tKUQC";
/// An album id the player names for the same track.
const ALBUM_ID: &str = "6uLU6hMCjMI75M1A2tKUQC";
/// The cover art the player names.
const COVER: &str = "https://i.scdn.co/image/a-song-cover";

/// A Spotify activity, after a game in the same session.
const PLAYING: &str = r#"[
   {"name":"Some Game","type":0},
   {"name":"Spotify","type":2,"details":"A Song","state":"An Artist",
    "sync_id":"4uLU6hMCjMI75M1A2tKUQC",
    "timestamps":{"start":0,"end":18446744073709551615}}
]"#;

/// The player answering for that track, mid-play, shuffled, repeating it.
fn playing() -> SpotifyState {
   SpotifyState {
      is_playing: true,
      progress_ms: Some(5_000),
      duration_ms: Some(200_000),
      track_id: Some(TRACK_ID.to_owned()),
      item_type: Some("track".to_owned()),
      title: "A Song".to_owned(),
      artists: "An Artist".to_owned(),
      album_id: Some(ALBUM_ID.to_owned()),
      album_name: Some("An Album".to_owned()),
      image_url: Some(COVER.to_owned()),
      shuffle: true,
      repeat: SpotifyRepeat::Track,
      volume_percent: Some(40),
      device_name: Some("Kitchen speaker".to_owned()),
      ..SpotifyState::default()
   }
}

scenario!(shows_a_track_from_ready_sessions, |app| {
   app.change(Change::SessionsInReady {
      activities: PLAYING,
   });

   let panel = app.panel().expect("READY's track is drawn");
   assert_eq!(panel.title, "A Song");
   assert_eq!(panel.subtitle, "An Artist");
   assert_eq!(panel.image, None);
   let progress = panel.progress.expect("timestamps draw progress");
   assert!(progress.value > 0.0 && progress.value < 1.0);
   assert_eq!(panel.buttons, ["Copy track link", "Open in Spotify"]);
});

scenario!(copies_the_track_link, |app| {
   app.change(Change::SessionsInReady {
      activities: PLAYING,
   });

   app.press_panel_button(0);

   assert_eq!(app.copied(), [format!(
      "https://open.spotify.com/track/{TRACK_ID}"
   )]);
});

scenario!(opens_the_track_link, |app| {
   app.change(Change::SessionsInReady {
      activities: PLAYING,
   });

   app.press_panel_button(1);

   assert_eq!(app.opened(), [format!(
      "https://open.spotify.com/track/{TRACK_ID}"
   )]);
});

scenario!(opens_a_track_in_the_spotify_app_when_enabled, |app| {
   app.spotify(Some(playing()));
   app.setting("spotify-uris").switch(true);
   app.change(Change::SessionsInReady {
      activities: PLAYING,
   });

   app.press_panel_title();

   assert_eq!(
      app.opened(),
      [format!("spotify:track:{TRACK_ID}")],
      "toasts: {:?}",
      app.toasts()
   );
});

scenario!(shows_cover_and_controls_from_the_player, |app| {
   app.spotify(Some(playing()));
   app.change(Change::SessionsInReady {
      activities: PLAYING,
   });

   let panel = app.panel().expect("the track is drawn");
   assert_eq!(panel.image.as_deref(), Some(COVER));
   assert_eq!(panel.subtitle, "An Artist\nAn Album");
   assert_eq!(
      panel.buttons,
      [
         "Shuffle on",
         "Previous",
         "Pause",
         "Next",
         "Repeat one",
         "Seek and volume",
         "Copy track link",
         "Open in Spotify",
      ]
   );
});

scenario!(podcast_episodes_do_not_get_track_links, |app| {
   let mut episode = playing();
   episode.item_type = Some("episode".to_owned());
   app.spotify(Some(episode));
   app.change(Change::SessionsInReady {
      activities: PLAYING,
   });

   let panel = app.panel().expect("the episode is drawn");
   assert_eq!(panel.title, "A Song");
   assert_eq!(
      panel.buttons,
      [
         "Shuffle on",
         "Previous",
         "Pause",
         "Next",
         "Repeat one",
         "Seek and volume",
      ]
   );
});

scenario!(paused_progress_uses_the_players_stopped_position, |app| {
   let mut paused = playing();
   paused.is_playing = false;
   paused.progress_ms = Some(42_000);
   app.spotify(Some(paused));
   app.change(Change::SessionsInReady {
      activities: PLAYING,
   });

   let progress = app
      .panel()
      .expect("the track is drawn")
      .progress
      .expect("the player reports a position");
   assert_eq!(progress.start, "0:42");
   assert_eq!(progress.end, "3:20");
});

scenario!(cover_from_the_sample_page_without_a_player, |app| {
   app.web(
      "https://open.spotify.com/oembed",
      200,
      &serde_json::json!({ "thumbnail_url": COVER }),
   );
   app.change(Change::SessionsInReady {
      activities: PLAYING,
   });

   let panel = app.panel().expect("the track is drawn");
   assert_eq!(panel.image.as_deref(), Some(COVER));
   assert_eq!(panel.buttons, ["Copy track link", "Open in Spotify"]);
});

scenario!(transport_buttons_steer_the_player, |app| {
   app.spotify(Some(playing()));
   app.change(Change::SessionsInReady {
      activities: PLAYING,
   });

   app.press_panel_button(2);
   app.press_panel_button(3);
   app.press_panel_button(0);
   app.press_panel_button(4);

   assert_eq!(
      app.spotify_actions(),
      ["pause", "next", "shuffle false", "repeat Off"]
   );
});

scenario!(previous_restarts_a_track_past_three_seconds, |app| {
   app.spotify(Some(playing()));
   app.change(Change::SessionsInReady {
      activities: PLAYING,
   });

   app.press_panel_button(1);

   assert_eq!(app.spotify_actions(), ["seek 0"]);
});

scenario!(seek_and_volume_dialog_slides_the_player, |app| {
   app.spotify(Some(playing()));
   app.change(Change::SessionsInReady {
      activities: PLAYING,
   });

   app.press_panel_menu();
   let page = app.page();
   assert_eq!(
      page.footer_buttons(),
      ["Copy track link", "Open in Spotify"]
   );

   page.slide(0, 42_000.0);
   page.slide(1, 25.0);

   assert_eq!(app.spotify_actions(), ["seek 42000", "volume 25"]);
});

scenario!(an_invalid_player_id_keeps_the_controls_dialog_open, |app| {
   let mut local_track = playing();
   local_track.track_id = Some("local-track-id".to_owned());
   app.spotify(Some(local_track));
   app.change(Change::SessionsInReady {
      activities: PLAYING,
   });

   app.press_panel_menu();
   assert_eq!(app.page().title(), "Spotify");

   // A successful control refreshes the player's state again. The local ID
   // should not make that refresh look like a different track.
   app.press_panel_button(2);
   assert_eq!(app.panel().unwrap().buttons[2], "Play");
   assert_eq!(app.page().title(), "Spotify");
});

scenario!(does_not_keep_old_metadata_when_the_player_changes_items, |app| {
   app.spotify(Some(playing()));
   app.change(Change::SessionsInReady {
      activities: PLAYING,
   });

   let mut next_track = playing();
   next_track.track_id = Some("3n3Ppam7vgaVa1iaRUc9Lp".to_owned());
   next_track.title.clear();
   next_track.artists.clear();
   next_track.album_id = None;
   next_track.album_name = None;
   next_track.image_url = None;
   app.spotify(Some(next_track));

   // The successful pause refresh sees the changed item and its empty metadata.
   app.press_panel_button(2);

   let panel = app.panel().expect("the new track is still shown");
   assert_eq!(panel.title, "");
   assert_eq!(panel.subtitle, "");
   assert_eq!(panel.image, None);
});

scenario!(does_not_offer_a_link_for_an_invalid_id, |app| {
   app.change(Change::SessionsInReady {
      activities: r#"[{"name":"Spotify","type":2,"details":"A Song","sync_id":"not-a-spotify-id"}]"#,
   });

   let panel = app.panel().expect("the Spotify activity is shown");
   assert_eq!(panel.title, "A Song");
   assert_eq!(panel.buttons, Vec::<String>::new());
});

scenario!(shows_and_clears_a_sessions_replace_track, |app| {
   app.change(Change::SignedIn);
   if !app.try_change(Change::SessionsReplace {
      activities: PLAYING,
   }) {
      return;
   }

   assert_eq!(app.panel().expect("track is drawn").title, "A Song");
   assert!(app.try_change(Change::SessionsReplace { activities: "[]" }));
   assert_eq!(app.panel(), None);
});

scenario!(clears_the_panel_when_a_track_expires, |app| {
   app.change(Change::SignedIn);
   if !app.try_change(Change::SessionsReplace {
      activities: r#"[{"name":"Spotify","type":2,"details":"An ended song","timestamps":{"start":1,"end":2}}]"#,
   }) {
      return;
   }

   assert_eq!(app.panel(), None);
});

scenario!(a_resumed_track_outlives_its_old_activity_timestamp, |app| {
   let mut paused = playing();
   paused.is_playing = false;
   paused.progress_ms = Some(5_000);
   app.spotify(Some(paused));
   app.change(Change::SessionsInReady {
      activities: r#"[{"name":"Spotify","type":2,"details":"A Song","state":"An Artist","sync_id":"4uLU6hMCjMI75M1A2tKUQC","timestamps":{"start":1,"end":2}}]"#,
   });

   app.press_panel_button(2);

   assert!(app.panel().is_some(), "the player resumed before the track ended");
   assert_eq!(app.spotify_actions(), ["play"]);
});

scenario!(repeated_session_updates_keep_one_panel, |app| {
   app.change(Change::SignedIn);
   if !app.try_change(Change::SessionsReplace {
      activities: PLAYING,
   }) {
      return;
   }
   assert!(app.try_change(Change::SessionsReplace {
      activities: PLAYING,
   }));

   let panel = app.panel().expect("track stays drawn");
   assert_eq!(panel.title, "A Song");
   assert_eq!(panel.buttons, ["Copy track link", "Open in Spotify"]);
});

scenario!(clicking_cover_toggles_expanded, |app| {
   app.spotify(Some(playing()));
   app.change(Change::SessionsInReady {
      activities: PLAYING,
   });

   assert!(!app.panel().expect("track is drawn").image_expanded);
   app.press_panel_image();
   assert!(app.panel().expect("track is drawn").image_expanded);
   app.press_panel_image();
   assert!(!app.panel().expect("track is drawn").image_expanded);
});

scenario!(clicking_title_opens_track_in_spotify, |app| {
   app.spotify(Some(playing()));
   app.change(Change::SessionsInReady {
      activities: PLAYING,
   });

   app.press_panel_title();

   assert_eq!(
      app.opened(),
      [format!("https://open.spotify.com/track/{TRACK_ID}")]
   );
});

scenario!(direct_panel_seek_seeks_player, |app| {
   app.spotify(Some(playing()));
   app.change(Change::SessionsInReady {
      activities: PLAYING,
   });

   app.seek_panel(0.5);

   assert_eq!(app.spotify_actions(), ["seek 100000"]);
});

scenario!(paused_track_persists_when_sessions_replace_drops, |app| {
   let mut paused = playing();
   paused.is_playing = false;
   paused.progress_ms = Some(42_000);
   app.spotify(Some(paused));
   app.change(Change::SignedIn);
   if !app.try_change(Change::SessionsReplace {
      activities: PLAYING,
   }) {
      return;
   }

   assert!(app.try_change(Change::SessionsReplace { activities: "[]" }));
   assert!(app.panel().is_some(), "paused track stays visible when presence drops");

   app.spotify(None);
   assert!(app.try_change(Change::SessionsReplace { activities: "[]" }));
   assert_eq!(app.panel(), None);
});
