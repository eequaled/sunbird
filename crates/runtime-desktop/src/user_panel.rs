//! Panels plugins add to the user area above the account row
//! (`phoenix.ui.addUserPanel`, and `ui.add-user-panel` for wasm plugins): an
//! image beside a title over a subtitle, a progress bar and a row of buttons.
//!
//! The detour on the user panel render only marks the thread while the render
//! runs. The render names its panel stack `user-panels` through `Div::id` (from
//! 2.0.101321 the div around it, `user-panels-host`), and
//! the composer's `Div::id` detour hands that div to [`join`], which puts a
//! spacer per panel first in it. The account area's background is a later
//! child that paints over the whole stack, so the panels themselves go in at
//! the render's last call, which wraps the finished stack: [`wrap_detour`]
//! appends them there, laid over their spacers.

use std::{
   cell::{
      Cell,
      RefCell,
   },
   ffi::c_void,
   panic::{
      self,
      AssertUnwindSafe,
   },
   ptr,
   sync::{
      Mutex,
      OnceLock,
      PoisonError,
      mpsc,
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::locate::user_panel::{
   Anchor,
   MOST_ARGS,
};

use crate::{
   accessories,
   gpui::{
      RawDiv,
      RcFnVtbl,
      W_FULL,
      gpui_px,
      gpui_rems,
      h_row,
      image_any,
      push_any,
      push_div,
      raw_div,
      str_to_any,
      style_div,
      svg_any,
      text_block,
      v_stack,
   },
   js,
   mana_theme,
   modal,
};

/// The id of the div the plugin panels join, set with the hook.
static ANCHOR: OnceLock<Anchor> = OnceLock::new();
/// Where among the render's arguments `&mut App` is, its last.
static APP_ARG: OnceLock<usize> = OnceLock::new();

/// A button on a plugin panel: its icon, else its label.
pub struct Button {
   pub id:     u64,
   pub label:  String,
   /// The SVG the plugin passed as its icon, registered for drawing.
   pub icon:   Option<&'static str>,
   /// Drawn in the theme's accent color, like a toggle that is on.
   pub active: bool,
}

/// A bar filled to `value` (0 to 1), with `start` and `end` under its ends.
pub struct Progress {
   pub value:   f32,
   pub start:   String,
   pub end:     String,
   pub seek_id: Option<u64>,
}

/// A plugin panel as the render draws it.
pub struct Panel {
   pub id:             u64,
   /// A URL drawn square before the title and subtitle, as tall as both.
   pub image:          Option<String>,
   pub image_expanded: bool,
   pub image_id:       Option<u64>,
   pub menu_id:        Option<u64>,
   pub title:          String,
   pub title_id:       Option<u64>,
   pub subtitle:       String,
   pub progress:       Option<Progress>,
   pub buttons:        Vec<Button>,
}

static PANELS: Mutex<Vec<Panel>> = Mutex::new(Vec::new());

/// The render with as many arguments as it may take. Forwarding more than it
/// reads only fills registers and stack slots it ignores.
type RenderFn =
   unsafe extern "C" fn(usize, usize, usize, usize, usize, usize, usize, usize) -> usize;

static ORIG: OnceLock<RenderFn> = OnceLock::new();

/// The wrap call's target: the return slot, the finished stack `Div`, and an
/// `Rc` it clones.
type WrapFn = unsafe extern "C" fn(usize, *mut u8, usize) -> usize;

static WRAP: OnceLock<WrapFn> = OnceLock::new();
/// Where the wrap call returns to, which tells it from the wrapper's other
/// callers on arm64.
#[cfg(arm64_desktop)]
static WRAP_RETURN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

thread_local! {
   /// Whether this thread is inside the user panel render.
   static IN_PANEL: Cell<bool> = const { Cell::new(false) };
   /// The panels [`join`] made room for in this render, which [`wrap_detour`]
   /// appends once Discord's children are in.
   static CARDS: RefCell<Vec<RawDiv>> = const { RefCell::new(Vec::new()) };
}

/// Buttons sit 1.25rem wide with 1.25rem between them, like the chat bar's.
const ICON_REMS: f32 = 1.25;
/// `CursorStyle::PointingHand`.
const CURSOR_POINTING_HAND: u8 = 5;
/// `AlignItems::Center`.
const ALIGN_CENTER: u8 = 4;
const JUSTIFY_CENTER: u8 = 4;
const POSITION_ABSOLUTE: u8 = 1;
const OVERFLOW_HIDDEN: u8 = 2;
const DISPLAY_NONE: u8 = 3;
const WHITE_SPACE_NOWRAP: u8 = 1;
/// A panel's padding and border (`12px` top/bottom + `2px` borders), its title
/// over its subtitle, and the gap before each part after them.
const PAD_PX: f32 = 12.0;
const FRAME_PX: f32 = 26.0;
const TEXT_PX: f32 = 44.0;
/// What each line after the first adds to the title and to the subtitle (a
/// plugin breaks long text with `\n`, which GPUI's text layout honors).
const TITLE_LINE_PX: f32 = 20.0;
const SUBTITLE_LINE_PX: f32 = 18.0;
const GAP_PX: f32 = 8.0;
const CARD_GAP_PX: f32 = 4.0;
const PROGRESS_PX: f32 = 26.0;
const BAR_PX: f32 = 4.0;
const BUTTONS_PX: f32 = 28.0;
/// The image is as tall as the title and subtitle, with a little room and
/// rounding.
const IMAGE_GAP_PX: f32 = 8.0;
const IMAGE_RADIUS_PX: f32 = 4.0;
const CARD_RADIUS_PX: f32 = 8.0;

fn expanded_px() -> f32 {
   crate::sidebar::last_width().map_or(280.0, |w| (w - PAD_PX * 2.0 - 2.0).clamp(220.0, 390.0))
}

/// How tall `panel` draws.
fn height(panel: &Panel) -> f32 {
   let mut px = if panel.image_expanded && panel.image.is_some() {
      FRAME_PX + expanded_px()
   } else {
      let extra =
         |text: &str| f32::from(u16::try_from(text.matches('\n').count()).unwrap_or(u16::MAX));
      extra(&panel.subtitle).mul_add(
         SUBTITLE_LINE_PX,
         extra(&panel.title).mul_add(TITLE_LINE_PX, FRAME_PX + TEXT_PX),
      )
   };
   if panel.progress.is_some() {
      px += GAP_PX + PROGRESS_PX;
   }
   if !panel.buttons.is_empty() {
      px += GAP_PX + BUTTONS_PX;
   }
   px
}

/// `gpui::MouseDownEvent` button offset and values.
const BUTTON: usize = 0x10;
const LEFT: u8 = 2;
const RIGHT: u8 = 3;
const SEEK_SEGMENTS: usize = 25;

/// Hooks the user panel render from [`crate::prepare`], after the composer
/// buttons hooked `Div::id`.
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   if !crate::composer::buttons::ids_hooked() {
      log::warn!("user panel: Div::id is not hooked, plugin panels stay off");
      return;
   }
   // Without it the times, labels and icons never join their parents.
   if !crate::gpui::supports_push_any() {
      log::warn!("user panel: Div::child for elements was not found, plugin panels stay off");
      return;
   }
   let found = match crate::located::get("user_panel::user_panels", || {
      phoenix_sigs::locate::user_panel::user_panels(ix)
   }) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("user panel: {err}, plugin panels stay off");
         return;
      },
   };
   if found.args > MOST_ARGS {
      log::warn!(
         "user panel: the render takes {} arguments, plugin panels stay off",
         found.args
      );
      return;
   }
   let _ = ANCHOR.set(found.anchor);
   let _ = APP_ARG.set(found.args - 1);
   // SAFETY: runs from `prepare` before Discord's threads, and `wrap_detour`
   // takes the wrap call's three arguments and returns its return slot.
   #[cfg(not(arm64_desktop))]
   let wrap = unsafe { image.hook_call(found.wrap, &[], wrap_detour as *const () as usize) };
   // SAFETY: as above, with the return address after the three arguments.
   #[cfg(arm64_desktop)]
   let wrap =
      unsafe { image.hook_sret_entry(found.wrapper, wrap_detour as *const () as usize, Some(3)) };
   let wrap = match wrap {
      Ok(target) => target,
      Err(err) => {
         log::warn!("user panel: wrap call: {err}, plugin panels stay off");
         return;
      },
   };
   #[cfg(arm64_desktop)]
   WRAP_RETURN.store(found.wrap + 4, std::sync::atomic::Ordering::Release);
   // SAFETY: the hook returned the wrapper's original entry, which has
   // `WrapFn`'s signature.
   let _ = WRAP.set(unsafe { std::mem::transmute::<usize, WrapFn>(wrap) });
   // SAFETY: runs from `prepare` before Discord's threads, and `detour` takes
   // at least the render's arguments and returns its return slot.
   let Some(orig) = (unsafe {
      crate::hook_sret::<RenderFn>(
         image,
         found.render,
         detour as *const () as usize,
         "user panel",
      )
   }) else {
      return;
   };
   let _ = ORIG.set(orig);
   log::info!("user panel: hooked the render @ {:#x}", found.render);
}

unsafe extern "C" fn detour(
   a0: usize,
   a1: usize,
   a2: usize,
   a3: usize,
   a4: usize,
   a5: usize,
   a6: usize,
   a7: usize,
) -> usize {
   let orig = *ORIG.get().expect("the detour only runs once ORIG is set");
   let app = [a0, a1, a2, a3, a4, a5, a6, a7][*APP_ARG.get().expect("set before the hook")];
   let outer = IN_PANEL.replace(true);
   let cards = CARDS.take();
   // The render's last argument is `&mut App`, which `img` takes on newer
   // builds; keep it on this thread while the render and panel cards build.
   // SAFETY: forwards every argument to the render.
   let out = crate::gpui::with_app(ptr::with_exposed_provenance_mut(app), || unsafe {
      orig(a0, a1, a2, a3, a4, a5, a6, a7)
   });
   IN_PANEL.set(outer);
   if !CARDS.replace(cards).is_empty() {
      // A `Div` has no drop of its own here, so cards the wrap call never took
      // leak.
      log::warn!("user panel: the render returned before its wrap call");
   }
   out
}

/// On arm64 the wrapper itself is hooked, and only its call from the render,
/// returning to `ret`, takes the panels.
unsafe extern "C" fn wrap_detour(slot: usize, stack: *mut u8, rc: usize, ret: usize) -> usize {
   let wrap = *WRAP.get().expect("the detour only runs once WRAP is set");
   #[cfg(arm64_desktop)]
   let ours = ret == WRAP_RETURN.load(std::sync::atomic::Ordering::Acquire);
   #[cfg(not(arm64_desktop))]
   let ours = {
      let _ = ret;
      true
   };
   if ours && crate::sidebar::collapsed() && !stack.is_null() {
      // Discord sizes the panel from the sidebar's width and never lays its
      // row out narrower than the 264 px the resize handle allows, so at the
      // rail's width the mic, headset and gear spill over the message box.
      // SAFETY: as below, `stack` is the render's finished stack `Div`.
      unsafe {
         let mut div = stack.cast::<RawDiv>().read_unaligned();
         style_div(&mut div, |s| s.set(s.at.display, DISPLAY_NONE));
         stack.cast::<RawDiv>().write_unaligned(div);
      }
   }
   let cards = if ours { CARDS.take() } else { Vec::new() };
   if !cards.is_empty() && !stack.is_null() {
      // SAFETY: `stack` is the render's finished stack `Div`, which the locator
      // checked the wrap call takes, and gets back the div it becomes. Appended
      // after Discord's children, the panels paint over the account area's
      // background.
      // Discord's local need not be as aligned as `RawDiv`'s scratch buffer.
      unsafe {
         let div = cards
            .into_iter()
            .fold(stack.cast::<RawDiv>().read_unaligned(), push_div);
         stack.cast::<RawDiv>().write_unaligned(div);
      }
   }
   // SAFETY: forwards the wrap call's own arguments.
   unsafe { wrap(slot, stack, rc) }
}

/// Whether the user panel render is hooked, so panels draw.
pub fn hooked() -> bool {
   ORIG.get().is_some()
}

/// Whether this thread is inside the user panel render.
pub fn inside() -> bool {
   IN_PANEL.get()
}

/// Whether the panels join the host div, which from 2.0.101321 floats over
/// the server rail and the channel list. Those scroll on under it, so a panel
/// there is a card of its own, as Discord's voice and account cards are,
/// rather than a see-through row.
fn floating() -> bool {
   ANCHOR.get() == Some(&Anchor::Host)
}

/// Whether `id` names the div the plugin panels join.
pub fn is_anchor(id: &[u8]) -> bool {
   ANCHOR.get().is_some_and(|anchor| anchor.id() == id)
}

/// Adds or replaces the panel with `panel.id` and redraws. Panels stay in id
/// order (the order they were added), so one hidden and shown again keeps its
/// place.
pub fn set(panel: Panel) {
   let mut panels = PANELS.lock().unwrap_or_else(PoisonError::into_inner);
   match panels.binary_search_by_key(&panel.id, |known| known.id) {
      Ok(at) => panels[at] = panel,
      Err(at) => panels.insert(at, panel),
   }
   drop(panels);
   accessories::invalidate_discord_windows();
}

pub fn remove(ids: &[u64]) {
   let mut panels = PANELS.lock().unwrap_or_else(PoisonError::into_inner);
   let before = panels.len();
   panels.retain(|panel| !ids.contains(&panel.id));
   if panels.len() != before {
      drop(panels);
      accessories::invalidate_discord_windows();
   }
}

/// Makes room for the plugin panels at the top of the panel stack `stack`
/// holds, a spacer per panel, and builds the panels to lay over them, which
/// [`wrap_detour`] appends once Discord's children are in.
pub fn join(stack: *mut RawDiv) {
   let _ = panic::catch_unwind(AssertUnwindSafe(|| {
      let panels = PANELS.lock().unwrap_or_else(PoisonError::into_inner);
      let mut top = 0.0;
      let mut room = Vec::new();
      let mut cards = Vec::new();
      for panel in panels.iter() {
         let px = height(panel);
         if let Some(card) = card(panel, top, px) {
            let px = if floating() { px + CARD_GAP_PX } else { px };
            room.push(px);
            cards.push(card);
            top += px;
         }
      }
      drop(panels);
      if cards.is_empty() {
         return;
      }
      // SAFETY: `stack` holds the div `Div::id` just returned, and gets back
      // the div it becomes.
      let mut div = unsafe { ptr::read(stack) };
      for px in room {
         if let Some(spacer) = spacer(px) {
            div = push_div(div, spacer);
         }
      }
      // SAFETY: as above.
      unsafe { ptr::write(stack, div) };
      CARDS.with_borrow_mut(|held| held.extend(cards));
   }));
}

/// Leaves room under the end of the server rail (`rail`) and of the channel
/// list (`channels`) for the plugin panels floating over them, since Discord
/// keeps those clear of its own cards only. Discord pads `channels` itself
/// after naming it, so that one takes a margin.
pub fn clear_under(id: &[u8], div: *mut RawDiv) {
   if id != b"rail" && id != b"channels" || !floating() {
      return;
   }
   let _ = panic::catch_unwind(AssertUnwindSafe(|| {
      let panels = PANELS.lock().unwrap_or_else(PoisonError::into_inner);
      let room: f32 = panels.iter().map(|panel| height(panel) + CARD_GAP_PX).sum();
      drop(panels);
      if room > 0.0 {
         // SAFETY: `div` holds the div `Div::id` just returned.
         style_div(unsafe { &mut *div }, |s| {
            let field = if id == b"rail" {
               s.at.padding[2]
            } else {
               s.at.margin[2]
            };
            s.length(field, gpui_px(room));
         });
      }
   }));
}

/// The room one panel takes in the stack.
fn spacer(px: f32) -> Option<RawDiv> {
   let mut spacer = raw_div()?;
   style_div(&mut spacer, |s| {
      s.length(s.at.size[0], W_FULL);
      s.length(s.at.size[1], gpui_px(px));
      s.float(s.at.flex_shrink, 0.0);
   });
   Some(spacer)
}

/// Panel `index`: its title over its subtitle, then its buttons spread across
/// the width. Over the floating user area it is a card of its own, and
/// otherwise a row set off from what follows by a line in the theme's border
/// color, showing the account area's background.
fn card(panel: &Panel, top: f32, px: f32) -> Option<RawDiv> {
   let palette = mana_theme::sunbird_palette();
   let line = mana_theme::color_to_hsla(palette.border, None);
   let track = line;
   let icon = mana_theme::color_to_hsla(palette.icon, None);
   let accent = mana_theme::color_to_hsla(palette.accent, None);
   let accent_bg = mana_theme::color_to_hsla(palette.accent, Some(0.18));
   let muted = mana_theme::color_to_hsla(palette.text_muted, None);
   let mut card = v_stack(GAP_PX)?;
   style_div(&mut card, |s| {
      s.set(s.at.position, POSITION_ABSOLUTE);
      s.length(s.at.inset[0], gpui_px(top));
      s.length(s.at.inset[1], gpui_px(0.0));
      s.length(s.at.inset[3], gpui_px(0.0));
      s.length(s.at.size[1], gpui_px(px));
      s.set(s.at.overflow_x, OVERFLOW_HIDDEN);
      s.set(s.at.white_space, WHITE_SPACE_NOWRAP);
      s.lengths(&s.at.padding, gpui_px(PAD_PX));
      if floating() {
         s.solid_background(mana_theme::color_to_hsla(
            mana_theme::gradient_tinted(palette.bg_surface),
            None,
         ));
         s.lengths(&s.at.corner_radii, gpui_px(CARD_RADIUS_PX));
         s.lengths(&s.at.border_widths, gpui_px(1.0));
      } else {
         s.length(s.at.border_widths[2], gpui_px(1.0));
      }
      s.hsla(s.at.border_color, line);
   });
   card = push_div(card, heading(panel)?);
   if let Some(progress) = &panel.progress {
      card = push_div(card, progress_bar(progress, track, accent, muted)?);
   }
   if !panel.buttons.is_empty() {
      let mut row = h_row(4.0, false)?;
      style_div(&mut row, |s| {
         s.length(s.at.size[0], W_FULL);
         s.set(s.at.align_items, ALIGN_CENTER);
         s.set(s.at.justify_content, JUSTIFY_CENTER);
      });
      for button in &panel.buttons {
         let color = if button.active { accent } else { icon };
         let bg = button.active.then_some(accent_bg);
         if let Some(cell) = button_cell(button, color, bg) {
            row = push_div(row, cell);
         }
      }
      card = push_div(card, row);
   }
   Some(card)
}

/// Attaches left-click and/or right-click handlers to `div`.
fn attach_clicks(div: &mut RawDiv, left_id: Option<u64>, right_id: Option<u64>) {
   let mut interactive = false;
   if let Some(id) = left_id {
      interactive |= modal::listen_mouse_down(div, id as *mut u8, &LEFT_MOUSE_VTBL);
   }
   if let Some(id) = right_id {
      interactive |= modal::listen_mouse_down(div, id as *mut u8, &RIGHT_MOUSE_VTBL);
   }
   if interactive {
      style_div(div, |s| s.set(s.at.mouse_cursor, CURSOR_POINTING_HAND));
   }
}

/// The panel's title over its subtitle, after its image when it has one, or the
/// expanded cover art when `image_expanded` is true.
fn heading(panel: &Panel) -> Option<RawDiv> {
   if panel.image_expanded
      && let Some(url) = &panel.image
   {
      let size = expanded_px();
      let mut wrap = v_stack(0.0)?;
      style_div(&mut wrap, |s| {
         s.length(s.at.size[0], W_FULL);
         s.set(s.at.align_items, ALIGN_CENTER);
      });
      if let Some(mut image) = image_any(url, size, size, 0.0) {
         let mut frame = raw_div()?;
         style_div(&mut frame, |s| {
            s.length(s.at.size[0], gpui_px(size));
            s.length(s.at.size[1], gpui_px(size));
            s.float(s.at.flex_shrink, 0.0);
            s.set(s.at.overflow_x, OVERFLOW_HIDDEN);
            s.lengths(&s.at.corner_radii, gpui_px(IMAGE_RADIUS_PX));
         });
         attach_clicks(&mut frame, panel.image_id, panel.menu_id);
         push_any(&mut frame, &mut image);
         wrap = push_div(wrap, frame);
      }
      return Some(wrap);
   }

   let mut text = text_block(&panel.title, &panel.subtitle)?;
   attach_clicks(&mut text, panel.title_id, panel.menu_id);
   let Some(url) = &panel.image else {
      return Some(text);
   };
   let mut row = h_row(IMAGE_GAP_PX, false)?;
   style_div(&mut row, |s| s.length(s.at.size[0], W_FULL));
   if let Some(mut image) = image_any(url, TEXT_PX, TEXT_PX, 0.0) {
      let mut frame = raw_div()?;
      style_div(&mut frame, |s| {
         s.length(s.at.size[0], gpui_px(TEXT_PX));
         s.length(s.at.size[1], gpui_px(TEXT_PX));
         s.float(s.at.flex_shrink, 0.0);
         s.set(s.at.overflow_x, OVERFLOW_HIDDEN);
         s.lengths(&s.at.corner_radii, gpui_px(IMAGE_RADIUS_PX));
      });
      attach_clicks(&mut frame, panel.image_id, panel.menu_id);
      push_any(&mut frame, &mut image);
      row = push_div(row, frame);
   }
   Some(push_div(row, text))
}

/// A bar in the theme's border color filled in its accent color, over a row
/// with the start and end labels in its muted text color.
fn progress_bar(
   progress: &Progress,
   track: [f32; 4],
   fill: [f32; 4],
   muted: [f32; 4],
) -> Option<RawDiv> {
   let mut part = v_stack(4.0)?;
   style_div(&mut part, |s| {
      s.length(s.at.size[0], W_FULL);
      s.length(s.at.size[1], gpui_px(PROGRESS_PX));
   });
   let mut bar_hit = raw_div()?;
   style_div(&mut bar_hit, |s| {
      s.length(s.at.size[0], W_FULL);
      s.length(s.at.size[1], gpui_px(10.0));
      s.set(s.at.justify_content, JUSTIFY_CENTER);
   });
   let mut bar = raw_div()?;
   style_div(&mut bar, |s| {
      s.length(s.at.size[0], W_FULL);
      s.length(s.at.size[1], gpui_px(BAR_PX));
      s.lengths(&s.at.corner_radii, gpui_px(BAR_PX / 2.0));
      s.solid_background(track);
   });
   let mut filled = raw_div()?;
   style_div(&mut filled, |s| {
      s.length(
         s.at.size[0],
         crate::gpui::fraction(progress.value.clamp(0.0, 1.0)),
      );
      s.length(s.at.size[1], gpui_px(BAR_PX));
      s.lengths(&s.at.corner_radii, gpui_px(BAR_PX / 2.0));
      s.solid_background(fill);
   });
   bar = push_div(bar, filled);
   bar_hit = push_div(bar_hit, bar);
   if let Some(seek_id) = progress.seek_id {
      let mut overlay = h_row(0.0, false)?;
      style_div(&mut overlay, |s| {
         s.set(s.at.position, POSITION_ABSOLUTE);
         s.length(s.at.inset[0], gpui_px(0.0));
         s.length(s.at.inset[1], gpui_px(0.0));
         s.length(s.at.inset[2], gpui_px(0.0));
         s.length(s.at.inset[3], gpui_px(0.0));
         s.length(s.at.size[0], W_FULL);
         s.length(s.at.size[1], W_FULL);
      });
      let mut interactive = false;
      for vtable in &SEEK_VTBL {
         let mut seg = raw_div()?;
         style_div(&mut seg, |s| {
            s.length(
               s.at.size[0],
               crate::gpui::fraction(1.0 / SEEK_SEGMENTS as f32),
            );
            s.length(s.at.size[1], W_FULL);
         });
         let listening = modal::listen_mouse_down(&mut seg, seek_id as *mut u8, vtable);
         if listening {
            style_div(&mut seg, |s| s.set(s.at.mouse_cursor, CURSOR_POINTING_HAND));
            interactive = true;
         }
         overlay = push_div(overlay, seg);
      }
      if interactive {
         bar_hit = push_div(bar_hit, overlay);
      }
   }
   part = push_div(part, bar_hit);
   let mut times = h_row(0.0, true)?;
   style_div(&mut times, |s| s.length(s.at.size[0], W_FULL));
   for text in [&progress.start, &progress.end] {
      let mut label = raw_div()?;
      style_div(&mut label, |s| {
         s.length(s.at.font_size, gpui_px(12.0));
         s.length(s.at.line_height, gpui_px(16.0));
         s.hsla(s.at.text_color, muted);
      });
      let mut text = str_to_any(text)?;
      push_any(&mut label, &mut text);
      times = push_div(times, label);
   }
   Some(push_div(part, times))
}

/// A button drawn like the chat bar's: its icon in Discord's interactive icon
/// color, or its label in that color without one.
fn button_cell(button: &Button, color: [f32; 4], bg: Option<[f32; 4]>) -> Option<RawDiv> {
   let mut cell = h_row(0.0, false)?;
   style_div(&mut cell, |s| {
      s.set(s.at.mouse_cursor, CURSOR_POINTING_HAND);
      s.lengths(&s.at.padding, gpui_px(6.0));
      s.lengths(&s.at.corner_radii, gpui_px(6.0));
      if let Some(bg) = bg {
         s.solid_background(bg);
      }
   });
   if let Some(mut icon) = button
      .icon
      .and_then(|path| svg_any(path, gpui_rems(ICON_REMS), color))
   {
      push_any(&mut cell, &mut icon);
   } else {
      let mut label = raw_div()?;
      style_div(&mut label, |s| {
         s.length(s.at.font_size, gpui_px(13.0));
         s.length(s.at.line_height, gpui_px(18.0));
         s.hsla(s.at.text_color, color);
      });
      let mut text = str_to_any(&button.label)?;
      push_any(&mut label, &mut text);
      cell = push_div(cell, label);
   }
   // The id is never 0, so the data pointer is never null.
   modal::listen_mouse_down(&mut cell, button.id as *mut u8, &MOUSE_VTBL);
   Some(cell)
}

/// A press on a panel button. It is zero-sized, so the button's id rides in its
/// data pointer, which GPUI never reads or frees.
static MOUSE_VTBL: RcFnVtbl = RcFnVtbl {
   drop_in_place: noop_drop as *const c_void,
   size:          0,
   align:         1,
   call_once:     mouse_press as *const c_void,
   call_mut:      mouse_press as *const c_void,
   call:          mouse_press as *const c_void,
   extra:         ptr::null(),
};

static LEFT_MOUSE_VTBL: RcFnVtbl = RcFnVtbl {
   drop_in_place: noop_drop as *const c_void,
   size:          0,
   align:         1,
   call_once:     left_mouse_press as *const c_void,
   call_mut:      left_mouse_press as *const c_void,
   call:          left_mouse_press as *const c_void,
   extra:         ptr::null(),
};

static RIGHT_MOUSE_VTBL: RcFnVtbl = RcFnVtbl {
   drop_in_place: noop_drop as *const c_void,
   size:          0,
   align:         1,
   call_once:     right_mouse_press as *const c_void,
   call_mut:      right_mouse_press as *const c_void,
   call:          right_mouse_press as *const c_void,
   extra:         ptr::null(),
};

const unsafe extern "C" fn noop_drop(_data: *mut u8) {}

unsafe fn seek_press_at(
   data: *const u8,
   event: *mut u8,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   step: u8,
) {
   let _ = panic::catch_unwind(|| {
      if phase == modal::PHASE_BUBBLE
         && modal::hovered(hitbox, window)
         && unsafe { event.add(BUTTON).read() } == LEFT
      {
         let seek_id = data as u64;
         if seek_id != 0 {
            seek(seek_id, step);
         }
      }
   });
}

macro_rules! seek_listeners {
   ($($name:ident = $step:literal),+ $(,)?) => {
      $(
         unsafe fn $name(
            data: *const u8,
            event: *mut u8,
            phase: u8,
            hitbox: *const c_void,
            window: *const c_void,
            _app: *mut u8,
         ) {
            unsafe { seek_press_at(data, event, phase, hitbox, window, $step) };
         }
      )+

      static SEEK_VTBL: [RcFnVtbl; SEEK_SEGMENTS] = [
         $(RcFnVtbl {
            drop_in_place: noop_drop as *const c_void,
            size:          0,
            align:         1,
            call_once:     $name as *const c_void,
            call_mut:      $name as *const c_void,
            call:          $name as *const c_void,
            extra:         ptr::null(),
         }),+
      ];
   };
}

seek_listeners!(
   seek_press_0 = 0,
   seek_press_1 = 1,
   seek_press_2 = 2,
   seek_press_3 = 3,
   seek_press_4 = 4,
   seek_press_5 = 5,
   seek_press_6 = 6,
   seek_press_7 = 7,
   seek_press_8 = 8,
   seek_press_9 = 9,
   seek_press_10 = 10,
   seek_press_11 = 11,
   seek_press_12 = 12,
   seek_press_13 = 13,
   seek_press_14 = 14,
   seek_press_15 = 15,
   seek_press_16 = 16,
   seek_press_17 = 17,
   seek_press_18 = 18,
   seek_press_19 = 19,
   seek_press_20 = 20,
   seek_press_21 = 21,
   seek_press_22 = 22,
   seek_press_23 = 23,
   seek_press_24 = 24,
);

/// Rust ABI like the `Fn::call` slot it fills, see `modal::scrim_press`.
unsafe fn mouse_press(
   data: *const u8,
   _event: *mut u8,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   _app: *mut u8,
) {
   let _ = panic::catch_unwind(|| {
      if phase == modal::PHASE_BUBBLE && modal::hovered(hitbox, window) {
         press(data as u64);
      }
   });
}

unsafe fn left_mouse_press(
   data: *const u8,
   event: *mut u8,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   _app: *mut u8,
) {
   let _ = panic::catch_unwind(|| {
      if phase == modal::PHASE_BUBBLE
         && modal::hovered(hitbox, window)
         && unsafe { event.add(BUTTON).read() } == LEFT
      {
         press(data as u64);
      }
   });
}

unsafe fn right_mouse_press(
   data: *const u8,
   event: *mut u8,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   app: *mut u8,
) {
   let _ = panic::catch_unwind(|| {
      if phase == modal::PHASE_BUBBLE
         && modal::hovered(hitbox, window)
         && unsafe { event.add(BUTTON).read() } == RIGHT
      {
         unsafe { modal::stop_propagation(app) };
         press(data as u64);
      }
   });
}

enum PanelAction {
   Press(u64),
   Seek(u64, u8),
}

fn worker() -> &'static mpsc::Sender<PanelAction> {
   static WORKER: OnceLock<mpsc::Sender<PanelAction>> = OnceLock::new();
   WORKER.get_or_init(|| {
      let (tx, rx) = mpsc::channel::<PanelAction>();
      let _ = std::thread::Builder::new()
         .name("sunbird-user-panel".to_owned())
         .spawn(move || {
            while let Ok(action) = rx.recv() {
               match action {
                  PanelAction::Press(id) => {
                     if id & phoenix_runtime::wasm::OWNED != 0 {
                        phoenix_runtime::wasm_button_pressed(id);
                     } else if let Some(engine) = phoenix_runtime::engine() {
                        js::ui::press_user_panel_button(&engine, id);
                     }
                  },
                  PanelAction::Seek(seek_id, step) => {
                     let frac = format!("{:.4}", (f32::from(step) + 0.5) / SEEK_SEGMENTS as f32);
                     phoenix_runtime::wasm_input(seek_id, frac);
                  },
               }
            }
         });
      tx
   })
}

/// Hands button `id`'s press to the one worker that calls into the plugins.
fn press(id: u64) {
   let _ = worker().send(PanelAction::Press(id));
}

/// Hands a progress bar seek to the one worker that calls into the plugins.
fn seek(seek_id: u64, step: u8) {
   let _ = worker().send(PanelAction::Seek(seek_id, step));
}
