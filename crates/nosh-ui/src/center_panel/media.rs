//! The media tab of the centre panel.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime};

use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use nosh_core::{Core, MediaCommand, MediaModel};

use super::art::{
    art_key, art_path, decode_art, is_remote_url, load_local_art, BrowserArt, LoadedArt, ART_SQUARE,
};
use super::marquee::Marquee;

/// Players publish the art URL before they finish writing the file, so a
/// failed read is retried once a second for this many ticks.
const ART_RETRIES: u8 = 10;

/// The media tab: cover art with the track text and transport controls on
/// top, then the seek bar and the volume slider. The widget keeps the last
/// model so the one-second tick can advance the elapsed time without waiting
/// for a D-Bus event.
pub(super) struct MediaView {
    root: gtk::Box,
    art: gtk::Overlay,
    art_icon: gtk::Image,
    art_image: gtk::Picture,
    /// Identifies the track the art belongs to. A Firefox-family browser can
    /// drop the art URL from its metadata while keeping the track, so the URL
    /// alone cannot tell the panel when to reload.
    art_key: RefCell<String>,
    /// The art URL of the current track, used by the retry loop.
    art_url: RefCell<String>,
    /// The player identity. It decides whether the browser art fallback runs.
    identity: RefCell<String>,
    /// The directory Firefox-family browsers write their artwork into. Only
    /// a Firefox-family player sets it, so another player's art directory
    /// never stands in for the browser's.
    art_dir: RefCell<Option<PathBuf>>,
    /// When the current track was first seen. Artwork older than this belongs
    /// to the previous track.
    track_started: Cell<Option<SystemTime>>,
    /// The first track may use whatever image the browser already has, since
    /// the shell can start long after the browser wrote it.
    allow_any_art: Cell<bool>,
    art_loaded: Cell<bool>,
    /// Whether a load for the current track is in flight.
    art_loading: Cell<bool>,
    /// Load attempts for the current track, every one counted against
    /// `ART_RETRIES`.
    art_retries: Cell<u8>,
    /// Bumped on every track change, so a load that finishes late for an
    /// earlier track is dropped.
    art_generation: Cell<u64>,
    marquee: Rc<Marquee>,
    artist: gtk::Label,
    previous: gtk::Button,
    play: gtk::Button,
    play_icon: gtk::Image,
    next: gtk::Button,
    seek: gtk::Scale,
    /// Whether the pointer holds the seek slider. Model updates leave a held
    /// knob alone, and the seek is sent once on release.
    seek_dragging: Rc<Cell<bool>>,
    /// Where the held seek knob is, sent on release.
    seek_pending: Cell<Option<f64>>,
    elapsed: gtk::Label,
    total: gtk::Label,
    volume: gtk::Scale,
    /// Whether the pointer holds the volume slider. Model updates leave a
    /// held knob alone, and follow external changes otherwise.
    volume_dragging: Rc<Cell<bool>>,
    volume_icon: gtk::Image,
    volume_value: gtk::Label,
    core: Rc<Core>,
    model: RefCell<MediaModel>,
    updated: Cell<Instant>,
}

impl MediaView {
    pub(super) fn new(core: Rc<Core>) -> Rc<Self> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.add_css_class("MediaPage");

        let sheet = gtk::Box::new(gtk::Orientation::Vertical, 10);
        sheet.add_css_class("MediaSheet");
        sheet.set_halign(gtk::Align::Fill);
        sheet.set_valign(gtk::Align::Center);

        // The art keeps the source aspect ratio, so the overlay is sized from
        // the image and centered in the sheet.
        let art = gtk::Overlay::new();
        art.add_css_class("MediaArt");
        art.set_halign(gtk::Align::Center);
        art.set_size_request(ART_SQUARE, ART_SQUARE);

        let art_image = gtk::Picture::new();
        art_image.add_css_class("MediaArtImage");
        art_image.set_content_fit(gtk::ContentFit::Cover);
        art_image.set_can_shrink(true);
        art_image.set_visible(false);
        let art_icon = gtk::Image::from_icon_name("audio-x-generic-symbolic");
        art_icon.add_css_class("MediaArtIcon");
        art_icon.set_halign(gtk::Align::Center);
        art_icon.set_valign(gtk::Align::Center);
        art_icon.set_can_target(false);

        let controls = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        controls.add_css_class("MediaControls");
        controls.set_halign(gtk::Align::Center);
        let previous = media_control("media-skip-backward-symbolic");
        let play_icon = gtk::Image::from_icon_name("media-playback-start-symbolic");
        let play = gtk::Button::new();
        play.add_css_class("MediaControl");
        play.add_css_class("MediaPlay");
        play.set_focus_on_click(false);
        play.set_child(Some(&play_icon));
        let next = media_control("media-skip-forward-symbolic");
        controls.append(&previous);
        controls.append(&play);
        controls.append(&next);

        let marquee = Marquee::new("Nothing playing");
        let artist = gtk::Label::new(Some("Start a player to see it here"));
        artist.add_css_class("MediaArtist");
        artist.set_xalign(0.5);
        artist.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        artist.set_single_line_mode(true);
        // Overlay children count toward the overlay width. This cap keeps a
        // long artist name from widening the art beyond its aspect ratio.
        artist.set_max_width_chars(18);

        let scrim = gtk::Box::new(gtk::Orientation::Vertical, 2);
        scrim.add_css_class("MediaArtScrim");
        scrim.set_halign(gtk::Align::Fill);
        scrim.set_valign(gtk::Align::End);
        scrim.append(marquee.widget());
        scrim.append(&artist);
        scrim.append(&controls);

        art.set_child(Some(&art_image));
        art.add_overlay(&art_icon);
        art.add_overlay(&scrim);
        sheet.append(&art);

        let seek = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        seek.add_css_class("MediaSeek");
        let elapsed = media_time("0:00");
        seek.append(&elapsed);
        let progress = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.001);
        progress.add_css_class("MediaSlider");
        progress.set_draw_value(false);
        progress.set_hexpand(true);
        progress.set_sensitive(false);
        seek.append(&progress);
        let total = media_time("--:--");
        seek.append(&total);
        sheet.append(&seek);

        let volume = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        volume.add_css_class("MediaVolume");
        let volume_icon = gtk::Image::from_icon_name("audio-volume-high-symbolic");
        volume_icon.add_css_class("MediaVolumeIcon");
        volume.append(&volume_icon);
        let level = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 100.0, 1.0);
        level.add_css_class("MediaSlider");
        level.set_draw_value(false);
        level.set_hexpand(true);
        level.set_sensitive(false);
        volume.append(&level);
        let value = gtk::Label::new(Some("--"));
        value.add_css_class("MediaVolumeValue");
        value.set_width_chars(3);
        volume.append(&value);
        sheet.append(&volume);

        root.append(&sheet);

        let view = Rc::new(Self {
            root,
            art,
            art_icon,
            art_image,
            art_key: RefCell::new(String::new()),
            art_url: RefCell::new(String::new()),
            identity: RefCell::new(String::new()),
            art_dir: RefCell::new(None),
            track_started: Cell::new(None),
            allow_any_art: Cell::new(true),
            art_loaded: Cell::new(false),
            art_loading: Cell::new(false),
            art_retries: Cell::new(0),
            art_generation: Cell::new(0),
            marquee,
            artist,
            previous,
            play,
            play_icon,
            next,
            seek: progress,
            seek_dragging: Rc::new(Cell::new(false)),
            seek_pending: Cell::new(None),
            elapsed,
            total,
            volume: level,
            volume_dragging: Rc::new(Cell::new(false)),
            volume_icon,
            volume_value: value,
            core,
            model: RefCell::new(MediaModel::default()),
            updated: Cell::new(Instant::now()),
        });

        {
            let core = Rc::clone(&view.core);
            view.previous
                .connect_clicked(move |_| core.send(MediaCommand::Previous));
        }
        {
            let core = Rc::clone(&view.core);
            view.play
                .connect_clicked(move |_| core.send(MediaCommand::PlayPause));
        }
        {
            let core = Rc::clone(&view.core);
            view.next
                .connect_clicked(move |_| core.send(MediaCommand::Next));
        }
        {
            let weak = Rc::downgrade(&view);
            view.seek.connect_change_value(move |_, _, value| {
                if let Some(view) = weak.upgrade() {
                    let value = value.clamp(0.0, 1.0);
                    if view.seek_dragging.get() {
                        // A drag sends one seek on release. Until then only
                        // the time label follows the knob.
                        view.seek_pending.set(Some(value));
                        let length = view.model.borrow().length;
                        if let Some(length) = length {
                            view.elapsed
                                .set_text(&format_duration(length.mul_f64(value)));
                        }
                    } else {
                        view.send_seek(value);
                    }
                }
                glib::Propagation::Proceed
            });
        }
        {
            let weak = Rc::downgrade(&view);
            track_drag(&view.seek, &view.seek_dragging, move || {
                if let Some(view) = weak.upgrade() {
                    if let Some(value) = view.seek_pending.take() {
                        view.send_seek(value);
                    }
                }
            });
        }
        {
            let weak = Rc::downgrade(&view);
            view.volume.connect_change_value(move |_, _, value| {
                if let Some(view) = weak.upgrade() {
                    // The core keeps only the last of queued volume changes,
                    // so a drag can follow the knob live.
                    view.core
                        .send(MediaCommand::SetVolume(value.clamp(0.0, 100.0) / 100.0));
                }
                glib::Propagation::Proceed
            });
        }
        track_drag(&view.volume, &view.volume_dragging, || {});
        view
    }

    pub(super) fn widget(&self) -> &gtk::Box {
        &self.root
    }

    /// Seeks to `progress` of the track. The shown position moves at once, so
    /// the knob does not jump back before the player reports the new one.
    fn send_seek(&self, progress: f64) {
        let Some(length) = self.model.borrow().length else {
            return;
        };
        let target = length.mul_f64(progress.clamp(0.0, 1.0));
        self.model.borrow_mut().position = target;
        self.updated.set(Instant::now());
        self.elapsed.set_text(&format_duration(target));
        self.core.send(MediaCommand::Seek(
            target.as_millis().min(u64::MAX as u128) as u64
        ));
    }

    /// Tells the core whether the media view is on screen. The service polls
    /// the playback position only when it is. The bar's title arrives over the
    /// watch.
    pub(super) fn set_visible(&self, visible: bool) {
        if visible {
            // Art written while the tab was hidden gets another round.
            self.art_retries.set(0);
        }
        self.core.send(MediaCommand::SetVisible(visible));
    }

    /// Shows the player the core picked.
    pub(super) fn render(self: &Rc<Self>, model: &MediaModel) {
        let active = model.is_active();
        let (title, subtitle) = if active {
            (model.title.clone(), model.subtitle())
        } else {
            (
                "Nothing playing".to_string(),
                "Start a player to see it here".to_string(),
            )
        };
        self.marquee.set_text(&title);
        self.artist.set_text(&subtitle);

        let playing = model.status.is_playing();
        self.play_icon.set_icon_name(Some(if playing {
            "media-playback-pause-symbolic"
        } else {
            "media-playback-start-symbolic"
        }));
        self.previous.set_sensitive(active && model.can_previous);
        self.next.set_sensitive(active && model.can_next);
        self.play
            .set_sensitive(active && (model.can_play || model.can_pause));
        self.seek
            .set_sensitive(active && model.can_seek && model.length.is_some());
        self.volume.set_sensitive(active);

        self.total.set_text(
            &model
                .length
                .map(format_duration)
                .unwrap_or_else(|| "--:--".to_string()),
        );
        if !self.seek_dragging.get() {
            self.elapsed.set_text(&format_duration(model.position));
            self.seek.set_value(model.progress());
        }

        let volume = (model.volume * 100.0).round().clamp(0.0, 100.0);
        if !self.volume_dragging.get() {
            self.volume.set_value(volume);
        }
        self.volume_value.set_text(&format!("{}%", volume as i32));
        self.volume_icon
            .set_icon_name(Some(volume_icon_name(volume / 100.0)));

        // The art loads when the track changes. The panel tick retries a
        // failed load, within the cap; a model update for the same track
        // does not, since it arrives every poll.
        let key = art_key(model);
        if *self.art_key.borrow() != key {
            let first = self.art_key.borrow().is_empty();
            *self.art_key.borrow_mut() = key;
            *self.art_url.borrow_mut() = model.art_url.clone();
            *self.identity.borrow_mut() = model.identity.clone();
            self.allow_any_art.set(first);
            self.track_started.set(Some(SystemTime::now()));
            self.art_loaded.set(false);
            self.art_loading.set(false);
            self.art_retries.set(0);
            self.art_generation
                .set(self.art_generation.get().wrapping_add(1));
            self.refresh_art();
        }

        *self.model.borrow_mut() = model.clone();
        self.updated.set(Instant::now());
    }

    /// Loads the cover art for the current track. A player may publish the URL
    /// before the file it points at is complete, so the panel tick keeps
    /// retrying instead of leaving the placeholder for the rest of the track.
    /// Firefox-family browsers sometimes omit the URL entirely while still
    /// writing the image, so that case falls back to the newest file in their
    /// artwork directory.
    ///
    /// Every attempt counts against `ART_RETRIES`. Files are read and decoded
    /// at the shown size on a worker thread, and remote URLs are fetched
    /// asynchronously, so the UI thread never waits on a load.
    fn refresh_art(self: &Rc<Self>) {
        if self.art_loaded.get() || self.art_loading.get() {
            return;
        }
        let attempts = self.art_retries.get();
        if attempts >= ART_RETRIES {
            return;
        }
        self.art_retries.set(attempts + 1);
        self.art_loading.set(true);

        let url = self.art_url.borrow().clone();
        let generation = self.art_generation.get();
        let weak = Rc::downgrade(self);

        if is_remote_url(&url) {
            glib::spawn_future_local(async move {
                let art = match gtk::gio::File::for_uri(&url).load_contents_future().await {
                    Ok((bytes, _)) => {
                        let bytes = bytes.to_vec();
                        gtk::gio::spawn_blocking(move || decode_art(&bytes))
                            .await
                            .ok()
                            .flatten()
                    }
                    Err(error) => {
                        tracing::debug!(%url, %error, "remote cover art could not be fetched");
                        None
                    }
                };
                if let Some(view) = weak.upgrade() {
                    // A failed fetch is not retried: the network or a missing
                    // URI handler will not change within a few seconds.
                    view.finish_art(generation, art, None, true);
                }
            });
            return;
        }

        let path = art_path(&url);
        let firefox = self.identity_is_firefox_family();
        if firefox {
            if let Some(parent) = path.as_deref().and_then(Path::parent) {
                *self.art_dir.borrow_mut() = Some(parent.to_path_buf());
            }
        }
        let browser = firefox.then(|| BrowserArt {
            dir: self.art_dir.borrow().clone(),
            since: if self.allow_any_art.get() {
                None
            } else {
                self.track_started.get()
            },
        });

        glib::spawn_future_local(async move {
            let loaded = gtk::gio::spawn_blocking(move || load_local_art(path, browser))
                .await
                .unwrap_or((None, None));
            if let Some(view) = weak.upgrade() {
                view.finish_art(generation, loaded.0, loaded.1, false);
            }
        });
    }

    /// Shows a finished load, unless the track changed meanwhile.
    fn finish_art(
        &self,
        generation: u64,
        art: Option<LoadedArt>,
        dir: Option<PathBuf>,
        remote: bool,
    ) {
        if generation != self.art_generation.get() {
            return;
        }
        self.art_loading.set(false);
        if let Some(dir) = dir {
            *self.art_dir.borrow_mut() = Some(dir);
        }
        let Some(art) = art else {
            if remote {
                self.art_retries.set(ART_RETRIES);
            }
            if self.art_retries.get() >= ART_RETRIES {
                tracing::debug!(
                    url = %self.art_url.borrow(),
                    "cover art could not be loaded"
                );
            }
            self.show_placeholder();
            return;
        };

        self.art.set_size_request(art.width, art.height);
        self.art_image.set_paintable(Some(&art.texture));
        self.art_image.set_visible(true);
        self.art_icon.set_visible(false);
        self.art_loaded.set(true);
    }

    fn identity_is_firefox_family(&self) -> bool {
        let identity = self.identity.borrow().to_ascii_lowercase();
        identity.contains("firefox") || identity.contains("zen") || identity.contains("mozilla")
    }

    fn show_placeholder(&self) {
        self.art.set_size_request(ART_SQUARE, ART_SQUARE);
        self.art_image.set_paintable(None::<&gdk::Texture>);
        self.art_image.set_visible(false);
        self.art_icon.set_visible(true);
    }

    /// Advances the elapsed label and slider between backend events. The
    /// backend model carries the position at the moment of its last read, so
    /// the time since then is added without changing the stored base.
    pub(super) fn advance(self: &Rc<Self>) {
        let (active, playing, length, position) = {
            let model = self.model.borrow();
            (
                model.is_active(),
                model.status.is_playing(),
                model.length,
                model.position,
            )
        };
        if !active {
            return;
        }

        self.refresh_art();

        if !playing {
            return;
        }
        let Some(length) = length else {
            return;
        };
        if length.is_zero() {
            return;
        }

        if self.seek_dragging.get() {
            return;
        }
        let position = (position + self.updated.get().elapsed()).min(length);
        self.elapsed.set_text(&format_duration(position));
        self.seek
            .set_value(position.as_secs_f64() / length.as_secs_f64());
    }
}

/// Keeps `dragging` true while the pointer holds `scale`, and runs `released`
/// when it lets go. The controller watches in the capture phase and never
/// claims the events, so the slider's own drag handling is unchanged. An
/// unmapped slider cannot be held, which also covers a release that never
/// arrives because the panel closed mid-drag.
fn track_drag(scale: &gtk::Scale, dragging: &Rc<Cell<bool>>, released: impl Fn() + 'static) {
    let released = Rc::new(released);
    let controller = gtk::EventControllerLegacy::new();
    controller.set_propagation_phase(gtk::PropagationPhase::Capture);
    {
        let dragging = Rc::clone(dragging);
        let released = Rc::clone(&released);
        controller.connect_event(move |_, event| {
            match event.event_type() {
                gdk::EventType::ButtonPress | gdk::EventType::TouchBegin => dragging.set(true),
                gdk::EventType::ButtonRelease
                | gdk::EventType::TouchEnd
                | gdk::EventType::TouchCancel
                    if dragging.replace(false) =>
                {
                    released();
                }
                _ => {}
            }
            glib::Propagation::Proceed
        });
    }
    scale.add_controller(controller);

    let dragging = Rc::clone(dragging);
    scale.connect_unmap(move |_| {
        if dragging.replace(false) {
            released();
        }
    });
}

fn media_control(icon_name: &str) -> gtk::Button {
    let button = gtk::Button::new();
    button.add_css_class("MediaControl");
    button.set_focus_on_click(false);
    button.set_child(Some(&gtk::Image::from_icon_name(icon_name)));
    button
}

fn media_time(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.add_css_class("MediaTime");
    label
}

fn format_duration(duration: Duration) -> String {
    let total = duration.as_secs();
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

fn volume_icon_name(volume: f64) -> &'static str {
    if volume <= 0.0 {
        "audio-volume-muted-symbolic"
    } else if volume < 0.33 {
        "audio-volume-low-symbolic"
    } else if volume < 0.66 {
        "audio-volume-medium-symbolic"
    } else {
        "audio-volume-high-symbolic"
    }
}
