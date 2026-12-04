#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        mpsc::{self, Receiver, TryRecvError},
    },
};

use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};
use image::{GrayImage, RgbImage};

#[cfg(not(target_arch = "wasm32"))]
use crate::export;
use crate::{
    HEIGHT, Result, WIDTH,
    dither::Algorithm,
    mono::MonoImage,
    pipeline::{
        BRIGHTNESS_RANGE, CONTRAST_RANGE, CROP_ZOOM_RANGE, Crop, CropBounds, Framing, GAMMA_RANGE,
        Settings, Source, auto_tone,
    },
};

struct Prepared {
    source: Arc<Source>,
    fit: GrayImage,
    crop: GrayImage,
    thumbnail: RgbImage,
}

impl Prepared {
    #[cfg(not(target_arch = "wasm32"))]
    fn open(path: &Path) -> Result<Self> {
        Self::from_source(Source::open(path)?)
    }

    #[cfg(target_arch = "wasm32")]
    fn decode(bytes: &[u8]) -> Result<Self> {
        Self::from_source(Source::decode(std::io::Cursor::new(bytes))?)
    }

    fn from_source(source: Source) -> Result<Self> {
        let source = Arc::new(source);
        let fit = source.prepare(Framing::Fit);
        let crop = source.prepare(Framing::Crop);
        let thumbnail = image::imageops::thumbnail(source.image(), WIDTH, HEIGHT);
        Ok(Self {
            source,
            fit,
            crop,
            thumbnail,
        })
    }

    fn gray(&self, framing: Framing) -> &GrayImage {
        match framing {
            Framing::Fit => &self.fit,
            Framing::Crop => &self.crop,
        }
    }
}

struct Pending {
    path: PathBuf,
    receiver: Receiver<std::result::Result<Prepared, String>>,
}

struct Loaded {
    #[cfg(not(target_arch = "wasm32"))]
    path: PathBuf,
    prepared: Prepared,
    mono: MonoImage,
    source_texture: TextureHandle,
    result_texture: TextureHandle,
    cached_crop: Crop,
    pending_crop: Option<PendingCrop>,
}

struct PendingCrop {
    selection: Crop,
    receiver: Receiver<std::result::Result<GrayImage, String>>,
}

struct PendingRender {
    revision: u64,
    receiver: Receiver<std::result::Result<MonoImage, String>>,
}

pub struct Editor {
    settings: Settings,
    loaded: Option<Loaded>,
    pending: Option<Pending>,
    pending_render: Option<PendingRender>,
    render_revision: u64,
    render_needed: bool,
    zoom: u32,
    crop: Crop,
    error: Option<String>,
    status: String,
    #[cfg(target_arch = "wasm32")]
    web_bridge: std::rc::Rc<std::cell::RefCell<WebBridge>>,
}

impl Default for Editor {
    fn default() -> Self {
        Self {
            settings: Settings::default(),
            loaded: None,
            pending: None,
            pending_render: None,
            render_revision: 0,
            render_needed: false,
            zoom: 2,
            crop: Crop::default(),
            error: None,
            status: "Open a PNG, JPEG, BMP, or WebP image to begin.".into(),
            #[cfg(target_arch = "wasm32")]
            web_bridge: Default::default(),
        }
    }
}

fn preview(mono: &MonoImage) -> ColorImage {
    let background = egui::Color32::from_rgb(0xd7, 0xd1, 0xca);
    ColorImage::new(
        [WIDTH as usize, HEIGHT as usize],
        mono.pixels()
            .pixels()
            .map(|pixel| {
                if pixel[0] == 0 {
                    egui::Color32::BLACK
                } else {
                    background
                }
            })
            .collect(),
    )
}

fn run_task<T: Send + 'static>(
    name: &'static str,
    operation: impl FnOnce() -> std::result::Result<T, String> + Send + 'static,
    ctx: Option<egui::Context>,
) -> Result<Receiver<std::result::Result<T, String>>> {
    let (sender, receiver) = mpsc::sync_channel(1);
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let _ = sender.send(operation());
            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
        })?;
    #[cfg(target_arch = "wasm32")]
    {
        let _ = name;
        let _ = sender.send(operation());
        if let Some(ctx) = ctx {
            ctx.request_repaint();
        }
    }
    Ok(receiver)
}

#[cfg(target_arch = "wasm32")]
#[derive(Default)]
struct WebBridge {
    upload: Option<(String, Vec<u8>)>,
    upload_error: Option<String>,
    save_result: Option<std::result::Result<String, String>>,
    picker_open: bool,
    save_pending: bool,
}

impl Editor {
    #[cfg(not(target_arch = "wasm32"))]
    fn open(&mut self, path: &Path, ctx: &egui::Context) -> Result<()> {
        let worker_path = path.to_path_buf();
        self.begin_open(
            path.to_path_buf(),
            move || Prepared::open(&worker_path).map_err(|error| error.to_string()),
            ctx,
        )
    }

    #[cfg(target_arch = "wasm32")]
    fn open_bytes(&mut self, name: String, bytes: Vec<u8>, ctx: &egui::Context) -> Result<()> {
        self.begin_open(
            PathBuf::from(name),
            move || Prepared::decode(&bytes).map_err(|error| error.to_string()),
            ctx,
        )
    }

    fn begin_open(
        &mut self,
        path: PathBuf,
        operation: impl FnOnce() -> std::result::Result<Prepared, String> + Send + 'static,
        ctx: &egui::Context,
    ) -> Result<()> {
        if self.pending.is_some() {
            return Err("an image is already loading".into());
        }
        self.pending = Some(Pending {
            path: path.clone(),
            receiver: run_task("image-loader", operation, Some(ctx.clone()))?,
        });
        self.error = None;
        self.status = format!("Loading {}…", path.display());
        Ok(())
    }

    fn poll_load(&mut self, ctx: &egui::Context) {
        let Some(pending) = &self.pending else { return };
        let result = match pending.receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("image loader stopped unexpectedly".into()),
        };
        let pending = self.pending.take().unwrap();
        if let Err(error) = result
            .map_err(Into::into)
            .and_then(|prepared| self.install(pending.path.clone(), prepared, ctx))
        {
            self.error = Some(format!("Cannot load {}: {error}", pending.path.display()));
            self.status = "Load failed; previous image retained.".into();
        }
    }

    fn install(&mut self, path: PathBuf, prepared: Prepared, ctx: &egui::Context) -> Result<()> {
        // Build the complete replacement before dropping the previous valid image.
        // Controls remain live while loading; render with the latest settings.
        let mut initial = self.settings.clone();
        if initial.algorithm == Algorithm::Dbs {
            initial.algorithm = Algorithm::FloydSteinberg;
            initial.serpentine = false;
        }
        let mono = initial.render(prepared.gray(self.settings.framing))?;
        let thumbnail = &prepared.thumbnail;
        let source_texture = ctx.load_texture(
            "source",
            ColorImage::from_rgb(
                [thumbnail.width() as usize, thumbnail.height() as usize],
                thumbnail.as_raw(),
            ),
            TextureOptions::NEAREST,
        );
        let result_texture = ctx.load_texture("result", preview(&mono), TextureOptions::NEAREST);
        self.status = format!(
            "Loaded {} · {}×{}",
            path.display(),
            prepared.source.image().width(),
            prepared.source.image().height()
        );
        self.loaded = Some(Loaded {
            #[cfg(not(target_arch = "wasm32"))]
            path,
            prepared,
            mono,
            source_texture,
            result_texture,
            cached_crop: Crop::default(),
            pending_crop: None,
        });
        self.crop = Crop::default();
        self.error = None;
        self.render_revision += 1;
        self.render_needed = self.settings.algorithm == Algorithm::Dbs;
        self.start_render()?;
        Ok(())
    }

    fn refresh(&mut self, previous: &Settings) -> Result<()> {
        if self.settings != *previous {
            self.render_preview()?;
        }
        Ok(())
    }

    fn render_preview(&mut self) -> Result<()> {
        self.settings.validate()?;
        self.render_revision += 1;
        self.render_needed = self.settings.algorithm == Algorithm::Dbs;
        if self.render_needed {
            return self.start_render();
        }
        if let Some(loaded) = &self.loaded {
            let mono = self
                .settings
                .render(loaded.prepared.gray(self.settings.framing))?;
            self.install_render(mono);
        }
        Ok(())
    }

    fn install_render(&mut self, mono: MonoImage) {
        if let Some(loaded) = &mut self.loaded {
            loaded
                .result_texture
                .set(preview(&mono), TextureOptions::NEAREST);
            loaded.mono = mono;
            self.error = None;
            if self.pending.is_none() {
                self.status = "Preview updated.".into();
            }
        }
    }

    fn start_render(&mut self) -> Result<()> {
        if !self.render_needed || self.pending_render.is_some() {
            return Ok(());
        }
        let Some(loaded) = &self.loaded else {
            return Ok(());
        };
        let settings = self.settings.clone();
        let gray = loaded.prepared.gray(settings.framing).clone();
        self.pending_render = Some(PendingRender {
            revision: self.render_revision,
            receiver: run_task(
                "dbs-renderer",
                move || settings.render(&gray).map_err(|error| error.to_string()),
                None,
            )?,
        });
        self.render_needed = false;
        Ok(())
    }

    fn poll_render(&mut self) -> Result<()> {
        if let Some(pending) = &self.pending_render {
            let result = match pending.receiver.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return Ok(()),
                Err(TryRecvError::Disconnected) => Err("DBS renderer stopped unexpectedly".into()),
            };
            let pending = self.pending_render.take().unwrap();
            if pending.revision == self.render_revision {
                self.install_render(
                    result.map_err(|error| -> Box<dyn std::error::Error> { error.into() })?,
                );
            }
        }
        self.start_render()
    }

    fn render_updating(&self) -> bool {
        self.settings.algorithm == Algorithm::Dbs
            && (self.render_needed
                || self
                    .pending_render
                    .as_ref()
                    .is_some_and(|pending| pending.revision == self.render_revision))
    }

    fn reset(&mut self) {
        self.settings = Settings::default();
        self.zoom = 2;
        self.crop = Crop::default();
    }

    fn reset_tone(&mut self) {
        let defaults = Settings::default();
        self.settings.brightness = defaults.brightness;
        self.settings.contrast = defaults.contrast;
        self.settings.gamma = defaults.gamma;
    }

    fn apply_auto_tone(&mut self) -> Result<()> {
        let loaded = self
            .loaded
            .as_ref()
            .ok_or("open an image before using auto tone")?;
        if self.pending.is_some() || self.crop_updating() {
            return Err("wait for the selected frame to finish preparing".into());
        }
        let (gray, content) = match self.settings.framing {
            Framing::Fit => (
                &loaded.prepared.fit,
                loaded.prepared.source.fit_content_bounds(),
            ),
            Framing::Crop => (
                &loaded.prepared.crop,
                CropBounds {
                    x: 0,
                    y: 0,
                    width: WIDTH,
                    height: HEIGHT,
                },
            ),
        };
        let tone = auto_tone(
            gray,
            content,
            self.settings.sharpen,
            [
                self.settings.brightness,
                self.settings.contrast,
                self.settings.gamma,
            ],
        )?;
        [
            self.settings.brightness,
            self.settings.contrast,
            self.settings.gamma,
        ] = tone;
        Ok(())
    }

    fn crop_updating(&self) -> bool {
        self.settings.framing == Framing::Crop
            && self
                .loaded
                .as_ref()
                .is_some_and(|loaded| loaded.cached_crop != self.crop)
    }

    fn update_crop(&mut self, ctx: &egui::Context) -> Result<()> {
        let Some(loaded) = &mut self.loaded else {
            return Ok(());
        };
        let mut changed = false;
        if let Some(pending) = &loaded.pending_crop {
            let result = match pending.receiver.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    Some(Err("crop worker stopped unexpectedly".into()))
                }
            };
            if let Some(result) = result {
                let pending = loaded.pending_crop.take().unwrap();
                if pending.selection == self.crop {
                    loaded.prepared.crop =
                        result.map_err(|error| -> Box<dyn std::error::Error> { error.into() })?;
                    loaded.cached_crop = pending.selection;
                    changed = self.settings.framing == Framing::Crop;
                }
            }
        }
        if self.settings.framing == Framing::Crop
            && loaded.cached_crop != self.crop
            && loaded.pending_crop.is_none()
        {
            self.crop = self.crop.constrained(
                loaded.prepared.source.image().width(),
                loaded.prepared.source.image().height(),
            )?;
            let selection = self.crop;
            let source = Arc::clone(&loaded.prepared.source);
            // No request queue: while this runs, the UI only retains the latest selection.
            loaded.pending_crop = Some(PendingCrop {
                selection,
                receiver: run_task(
                    "crop-preparer",
                    move || {
                        source
                            .prepare_crop(selection)
                            .map_err(|error| error.to_string())
                    },
                    Some(ctx.clone()),
                )?,
            });
        }
        if changed {
            self.render_preview()?;
        }
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn save_selection(&mut self, selection: Option<&Path>) -> Result<()> {
        let Some(path) = selection else {
            self.status =
                "No export selected. If no dialog appeared, check the desktop portal.".into();
            return Ok(());
        };
        if let Some(loaded) = &self.loaded {
            // The native save dialog approved replacement; new paths still use no-clobber.
            let overwrite = path.symlink_metadata().is_ok();
            export::save(&loaded.mono, &loaded.path, path, overwrite)?;
            self.error = None;
            self.status = format!("Exported {}", path.display());
        }
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn toolbar(&mut self, ui: &mut egui::Ui) {
        if ui
            .add_enabled(
                self.pending.is_none(),
                egui::Button::new("Open image…").min_size(egui::vec2(110.0, 32.0)),
            )
            .clicked()
        {
            if let Some(path) = rfd::FileDialog::new()
                .add_filter("Images", &["png", "jpg", "jpeg", "bmp", "webp"])
                .pick_file()
            {
                if let Err(error) = self.open(&path, ui.ctx()) {
                    self.error = Some(format!("Cannot load {}: {error}", path.display()));
                }
            } else {
                self.status =
                    "No image selected. If no dialog appeared, check the desktop portal.".into();
            }
        }
        if ui
            .add_enabled(
                self.loaded.is_some() && self.pending.is_none(),
                egui::Button::new("Export BMP…").min_size(egui::vec2(120.0, 32.0)),
            )
            .clicked()
        {
            let selection = rfd::FileDialog::new()
                .add_filter("1-bit BMP", &["bmp"])
                .set_file_name("off-image.bmp")
                .save_file();
            if let Err(error) = self.save_selection(selection.as_deref()) {
                self.error = Some(format!("Cannot export: {error}"));
            }
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn poll_web(&mut self, ctx: &egui::Context) {
        let (upload, upload_error, save_result) = {
            let mut bridge = self.web_bridge.borrow_mut();
            (
                bridge.upload.take(),
                bridge.upload_error.take(),
                bridge.save_result.take(),
            )
        };
        if let Some(error) = upload_error {
            self.error = Some(error);
        }
        if let Some((name, bytes)) = upload
            && let Err(error) = self.open_bytes(name.clone(), bytes, ctx)
        {
            self.error = Some(format!("Cannot load {name}: {error}"));
        }
        if let Some(result) = save_result {
            self.web_bridge.borrow_mut().save_pending = false;
            match result {
                Ok(name) if name == "Export cancelled" => {
                    self.status = "Export cancelled.".into();
                }
                Ok(name) => {
                    self.error = None;
                    self.status = format!("Exported {name}");
                }
                Err(error) => self.error = Some(format!("Cannot export: {error}")),
            }
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn toolbar(&mut self, ui: &mut egui::Ui) {
        let picker_open = self.web_bridge.borrow().picker_open;
        if ui
            .add_enabled(
                self.pending.is_none() && !picker_open,
                egui::Button::new("Open image…").min_size(egui::vec2(110.0, 32.0)),
            )
            .clicked()
        {
            self.web_bridge.borrow_mut().picker_open = true;
            let bridge = self.web_bridge.clone();
            let ctx = ui.ctx().clone();
            wasm_bindgen_futures::spawn_local(async move {
                if let Some(file) = rfd::AsyncFileDialog::new()
                    .add_filter("Images", &["png", "jpg", "jpeg", "bmp", "webp"])
                    .pick_file()
                    .await
                {
                    if file.inner().size() > crate::pipeline::MAX_DECODE_BYTES as f64 {
                        bridge.borrow_mut().upload_error =
                            Some("Image file exceeds 256 MiB; choose a smaller file.".into());
                    } else {
                        let name = file.file_name();
                        let bytes = file.read().await;
                        bridge.borrow_mut().upload = Some((name, bytes));
                    }
                }
                bridge.borrow_mut().picker_open = false;
                ctx.request_repaint();
            });
        }
        let save_pending = self.web_bridge.borrow().save_pending;
        if ui
            .add_enabled(
                self.loaded.is_some() && self.pending.is_none() && !save_pending,
                egui::Button::new("Export BMP…").min_size(egui::vec2(120.0, 32.0)),
            )
            .clicked()
        {
            let mono = self.loaded.as_ref().unwrap().mono.clone();
            self.web_bridge.borrow_mut().save_pending = true;
            let bridge = self.web_bridge.clone();
            let ctx = ui.ctx().clone();
            wasm_bindgen_futures::spawn_local(async move {
                let result = if let Some(file) = rfd::AsyncFileDialog::new()
                    .set_file_name("off-image.bmp")
                    .save_file()
                    .await
                {
                    let name = file.file_name();
                    let mut bytes = Vec::new();
                    match crate::bmp::write(&mono, &mut bytes) {
                        Ok(()) => file
                            .write(&bytes)
                            .await
                            .map(|()| name)
                            .map_err(|error| error.to_string()),
                        Err(error) => Err(error.to_string()),
                    }
                } else {
                    Ok("Export cancelled".into())
                };
                bridge.borrow_mut().save_result = Some(result);
                ctx.request_repaint();
            });
        }
    }

    fn controls(&mut self, ui: &mut egui::Ui) -> egui::Response {
        ui.heading("Framing");
        ui.radio_value(
            &mut self.settings.framing,
            Framing::Fit,
            "Fit · white margins",
        );
        ui.radio_value(
            &mut self.settings.framing,
            Framing::Crop,
            "Fill · interactive crop",
        );
        if self.settings.framing == Framing::Crop {
            ui.small(format!(
                "Crop zoom: {:.1}× · wheel to zoom, drag to pan",
                self.crop.zoom
            ));
        }
        ui.add_space(8.0);
        ui.heading("Dithering");
        for (algorithm, label) in [
            (Algorithm::FloydSteinberg, "Floyd–Steinberg"),
            (Algorithm::Bayer, "Ordered Bayer"),
            (Algorithm::Atkinson, "Atkinson"),
            (Algorithm::Stucki, "Stucki"),
            (Algorithm::BlueNoise, "Blue noise"),
            (Algorithm::Sierra, "Sierra"),
            (Algorithm::Burkes, "Burkes"),
            (Algorithm::JarvisJudiceNinke, "Jarvis–Judice–Ninke"),
            (Algorithm::Riemersma, "Riemersma"),
            (Algorithm::ClusteredDot, "Clustered dot"),
            (Algorithm::Sauvola, "Sauvola · local threshold"),
            (Algorithm::Ostromoukhov, "Ostromoukhov"),
            (Algorithm::Dbs, "DBS · optimized (slower)"),
            (Algorithm::Threshold, "Threshold"),
        ] {
            ui.radio_value(&mut self.settings.algorithm, algorithm, label);
        }
        if self.settings.algorithm == Algorithm::Threshold {
            ui.add(egui::Slider::new(&mut self.settings.threshold, 0..=255).text("Cutoff"));
        }
        ui.add_enabled_ui(self.settings.algorithm.supports_serpentine(), |ui| {
            ui.checkbox(&mut self.settings.serpentine, "Serpentine scan");
        });
        if self.settings.algorithm == Algorithm::Ostromoukhov {
            ui.small("Always uses serpentine scanning.");
        }
        ui.checkbox(&mut self.settings.sharpen, "Mild sharpening");
        ui.add_space(8.0);
        ui.heading("Tone");
        for (label, value, range) in [
            (
                "Brightness",
                &mut self.settings.brightness,
                BRIGHTNESS_RANGE,
            ),
            ("Contrast", &mut self.settings.contrast, CONTRAST_RANGE),
            ("Gamma", &mut self.settings.gamma, GAMMA_RANGE),
        ] {
            let label = ui.label(label);
            ui.add(egui::Slider::new(value, range))
                .labelled_by(label.id);
        }
        ui.checkbox(&mut self.settings.invert, "Invert black / white");
        ui.add_space(8.0);
        ui.separator();
        let auto_tone_button = ui
            .add_enabled_ui(
                self.loaded.is_some() && self.pending.is_none() && !self.crop_updating(),
                |ui| ui.add_sized([ui.available_width(), 30.0], egui::Button::new("Auto tone")),
            )
            .inner;
        if auto_tone_button.clicked()
            && let Err(error) = self.apply_auto_tone()
        {
            self.error = Some(error.to_string());
        }
        if ui
            .add_sized(
                [ui.available_width(), 30.0],
                egui::Button::new("Reset tone"),
            )
            .clicked()
        {
            self.reset_tone();
        }
        if ui
            .add_sized(
                [ui.available_width(), 30.0],
                egui::Button::new("Reset controls"),
            )
            .clicked()
        {
            self.reset();
        }
        auto_tone_button
    }

    fn zoom_control(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Preview zoom");
            for zoom in 1..=3 {
                ui.selectable_value(&mut self.zoom, zoom, format!("{zoom}×"));
            }
        });
    }

    fn preview_views(&mut self, ui: &mut egui::Ui) -> egui::scroll_area::ScrollAreaOutput<()> {
        // Integer physical-pixel zoom, independent of the desktop's UI scaling.
        let scale = self.zoom as f32 / ui.ctx().pixels_per_point();
        egui::ScrollArea::both().show(ui, |ui| {
            ui.vertical(|ui| {
                egui::Frame::group(ui.style())
                    .inner_margin(12.0)
                    .show(ui, |ui| {
                        ui.vertical(|ui| {
                            ui.strong("Source / crop editor");
                            ui.add_space(8.0);
                            self.source_view(ui, scale);
                        });
                    });
                egui::Frame::group(ui.style())
                    .inner_margin(12.0)
                    .show(ui, |ui| {
                        ui.vertical(|ui| {
                            ui.strong("400 × 240 · export preview");
                            ui.add_space(8.0);
                            let loaded = self.loaded.as_ref().unwrap();
                            ui.image((
                                loaded.result_texture.id(),
                                loaded.result_texture.size_vec2() * scale,
                            ));
                            if self.crop_updating() {
                                ui.spinner();
                                ui.label("Updating crop… Export uses the displayed preview.");
                            }
                            if self.render_updating() {
                                ui.spinner();
                                ui.label("Optimizing DBS… Export uses the displayed preview.");
                            }
                        });
                    });
            });
        })
    }

    fn source_view(&mut self, ui: &mut egui::Ui, scale: f32) {
        let Some(loaded) = &self.loaded else { return };
        if self.settings.framing == Framing::Fit {
            ui.image((
                loaded.source_texture.id(),
                loaded.source_texture.size_vec2() * scale,
            ));
            return;
        }
        let (width, height) = loaded.prepared.source.image().dimensions();
        let bounds = self.crop.bounds(width, height).expect("validated crop");
        let uv = egui::Rect::from_min_max(
            egui::pos2(
                bounds.x as f32 / width as f32,
                bounds.y as f32 / height as f32,
            ),
            egui::pos2(
                (bounds.x + bounds.width) as f32 / width as f32,
                (bounds.y + bounds.height) as f32 / height as f32,
            ),
        );
        let response = ui.add(
            egui::Image::new((
                loaded.source_texture.id(),
                egui::vec2(WIDTH as f32, HEIGHT as f32) * scale,
            ))
            .uv(uv)
            .sense(egui::Sense::click_and_drag()),
        ).on_hover_text("Wheel: crop zoom (1×–16×). Drag: pan image.\nKeyboard: Tab to frame, arrows pan, +/− zoom.");
        if response.clicked() || response.drag_started() {
            response.request_focus();
        }
        ui.painter().rect_stroke(
            response.rect,
            0.0,
            egui::Stroke::new(1.0_f32, egui::Color32::YELLOW),
            egui::StrokeKind::Inside,
        );
        let mut crop = self.crop;
        if response.has_focus() {
            ui.memory_mut(|memory| {
                memory.set_focus_lock_filter(
                    response.id,
                    egui::EventFilter {
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        ..Default::default()
                    },
                )
            });
            let (dx, dy, zoom) = ui.input_mut(|input| {
                let mut pressed = |key| {
                    i32::from(
                        input.consume_key(egui::Modifiers::NONE, key)
                            || input.consume_key(egui::Modifiers::SHIFT, key),
                    )
                };
                (
                    pressed(egui::Key::ArrowRight) - pressed(egui::Key::ArrowLeft),
                    pressed(egui::Key::ArrowDown) - pressed(egui::Key::ArrowUp),
                    pressed(egui::Key::Plus) + pressed(egui::Key::Equals)
                        - pressed(egui::Key::Minus),
                )
            });
            crop.zoom = (crop.zoom * 1.1_f64.powi(zoom))
                .clamp(*CROP_ZOOM_RANGE.start(), *CROP_ZOOM_RANGE.end());
            match crop.pan(f64::from(dx) * 0.05, f64::from(dy) * 0.05, width, height) {
                Ok(panned) => crop = panned,
                Err(error) => self.error = Some(error.to_string()),
            }
        }
        if response.dragged() {
            let delta = ui.input(|input| input.pointer.delta());
            match crop.pan(
                f64::from(delta.x / response.rect.width()),
                f64::from(delta.y / response.rect.height()),
                width,
                height,
            ) {
                Ok(panned) => crop = panned,
                Err(error) => self.error = Some(error.to_string()),
            }
        }
        if response.hovered() {
            let scroll = ui.input_mut(|input| {
                let delta = input.smooth_scroll_delta.y;
                input.smooth_scroll_delta = egui::Vec2::ZERO;
                delta
            });
            crop.zoom = (crop.zoom * (f64::from(scroll) * 0.005).exp())
                .clamp(*CROP_ZOOM_RANGE.start(), *CROP_ZOOM_RANGE.end());
        }
        match crop.constrained(width, height) {
            Ok(crop) => self.crop = crop,
            Err(error) => self.error = Some(error.to_string()),
        }
    }
}

impl eframe::App for Editor {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        #[cfg(target_arch = "wasm32")]
        self.poll_web(ctx);
        self.poll_load(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let previous = self.settings.clone();
        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.heading("R47 OFF-image");
                ui.add_space(24.0);
                self.toolbar(ui);
                if self.pending.is_some() {
                    ui.spinner();
                    ui.label("Loading image…");
                }
            });
            ui.add_space(8.0);
        });
        egui::Panel::left("controls")
            .default_size(240.0)
            .resizable(false)
            .show(ui, |ui| {
                ui.add_space(12.0);
                ui.spacing_mut().item_spacing.y = 8.0;
                ui.spacing_mut().slider_width = 150.0;
                egui::ScrollArea::vertical().show(ui, |ui| self.controls(ui));
            });
        if let Err(error) = self.refresh(&previous) {
            self.error = Some(error.to_string());
        }
        egui::Panel::bottom("status").show(ui, |ui| {
            if let Some(error) = &self.error {
                ui.colored_label(egui::Color32::RED, format!("Error: {error}"));
            }
            ui.label(&self.status);
            ui.small("400×240 · 1-bit BMP · R47 hardware compatibility not yet verified");
        });
        egui::CentralPanel::default().show(ui, |ui| {
            self.zoom_control(ui);
            ui.add_space(16.0);
            if self.loaded.is_some() {
                self.preview_views(ui);
            } else {
                ui.centered_and_justified(|ui| {
                    ui.label("Open an image to create your calculator's OFF screen.");
                });
            }
        });
        if let Err(error) = self.update_crop(&ctx) {
            self.error = Some(error.to_string());
        }
        if let Err(error) = self.poll_render() {
            self.error = Some(error.to_string());
        }
        if self.pending_render.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finish_render(editor: &mut Editor) {
        while let Some(pending) = &editor.pending_render {
            let result = pending.receiver.recv().unwrap();
            let (sender, receiver) = mpsc::sync_channel(1);
            sender.send(result).unwrap();
            editor.pending_render.as_mut().unwrap().receiver = receiver;
            editor.poll_render().unwrap();
        }
    }

    // Wait for a real worker without sleeps, then exercise the UI's polling path.
    fn load(editor: &mut Editor, path: &Path, ctx: &egui::Context) {
        editor.open(path, ctx).unwrap();
        let pending = editor.pending.as_mut().unwrap();
        let result = pending.receiver.recv().unwrap();
        let (sender, receiver) = mpsc::sync_channel(1);
        sender
            .send(result)
            .unwrap_or_else(|_| panic!("receiver dropped"));
        pending.receiver = receiver;
        editor.poll_load(ctx);
        assert!(editor.pending.is_none());
    }

    #[test]
    fn auto_tone_updates_only_tone_sliders_and_refreshes_preview() {
        fn controls_frame(
            editor: &mut Editor,
            ctx: &egui::Context,
            events: Vec<egui::Event>,
        ) -> egui::Rect {
            let mut button = None;
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(600.0, 1800.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        button = Some(editor.controls(ui).rect);
                    });
                },
            );
            output.drop_without_applying_deltas();
            button.unwrap()
        }

        let ctx = egui::Context::default();
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("low-contrast.png");
        RgbImage::from_fn(WIDTH, HEIGHT, |x, _| {
            let value = 90 + (x * 70 / (WIDTH - 1)) as u8;
            image::Rgb([value; 3])
        })
        .save(&input)
        .unwrap();
        let mut editor = Editor::default();
        load(&mut editor, &input, &ctx);
        editor.settings.algorithm = Algorithm::Threshold;
        editor.settings.threshold = 100;
        editor.settings.sharpen = true;
        editor.settings.serpentine = true;
        editor.settings.invert = true;
        let previous = editor.settings.clone();
        let button = controls_frame(&mut editor, &ctx, vec![]);
        let pointer = button.center();
        controls_frame(
            &mut editor,
            &ctx,
            vec![
                egui::Event::PointerMoved(pointer),
                egui::Event::PointerButton {
                    pos: pointer,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        controls_frame(
            &mut editor,
            &ctx,
            vec![egui::Event::PointerButton {
                pos: pointer,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert_ne!(
            [
                editor.settings.brightness,
                editor.settings.contrast,
                editor.settings.gamma
            ],
            [previous.brightness, previous.contrast, previous.gamma]
        );
        editor.refresh(&previous).unwrap();
        let loaded = editor.loaded.as_ref().unwrap();
        assert_eq!(
            loaded.mono,
            editor
                .settings
                .render(loaded.prepared.gray(editor.settings.framing))
                .unwrap()
        );
        assert_eq!(editor.settings.algorithm, previous.algorithm);
        assert_eq!(editor.settings.threshold, previous.threshold);
        assert_eq!(editor.settings.sharpen, previous.sharpen);
        assert_eq!(editor.settings.serpentine, previous.serpentine);
        assert_eq!(editor.settings.invert, previous.invert);

        let auto_settings = editor.settings.clone();
        editor.reset_tone();
        assert_eq!(
            [
                editor.settings.brightness,
                editor.settings.contrast,
                editor.settings.gamma
            ],
            [
                Settings::default().brightness,
                Settings::default().contrast,
                Settings::default().gamma
            ]
        );
        assert_eq!(editor.settings.algorithm, auto_settings.algorithm);
        assert_eq!(editor.settings.threshold, auto_settings.threshold);
        assert_eq!(editor.settings.sharpen, auto_settings.sharpen);
        assert_eq!(editor.settings.serpentine, auto_settings.serpentine);
        assert_eq!(editor.settings.invert, auto_settings.invert);
        editor.refresh(&auto_settings).unwrap();
        let loaded = editor.loaded.as_ref().unwrap();
        assert_eq!(
            loaded.mono,
            editor
                .settings
                .render(loaded.prepared.gray(editor.settings.framing))
                .unwrap()
        );

        let before_reset = editor.settings.clone();
        editor.reset();
        editor.refresh(&before_reset).unwrap();
        assert_eq!(editor.settings, Settings::default());
        assert_eq!(
            editor.loaded.as_ref().unwrap().mono,
            editor
                .loaded
                .as_ref()
                .unwrap()
                .prepared
                .source
                .convert(&Settings::default())
                .unwrap()
        );
    }

    fn finish_crop(editor: &mut Editor, ctx: &egui::Context) {
        let pending = editor
            .loaded
            .as_mut()
            .unwrap()
            .pending_crop
            .as_mut()
            .unwrap();
        let result = pending.receiver.recv().unwrap();
        let (sender, receiver) = mpsc::sync_channel(1);
        sender.send(result).unwrap();
        pending.receiver = receiver;
        editor.update_crop(ctx).unwrap();
    }

    #[test]
    fn previews_stack_at_integer_zoom_and_scroll_without_changing_export() {
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("input.bmp");
        let output = directory.path().join("output.bmp");
        std::fs::write(
            &input,
            include_bytes!("../tests/fixtures/magic-numbers.bmp"),
        )
        .unwrap();
        for pixels_per_point in [1.0, 1.5] {
            for zoom in 1..=3 {
                for framing in [Framing::Fit, Framing::Crop] {
                    let ctx = egui::Context::default();
                    ctx.set_pixels_per_point(pixels_per_point);
                    let mut editor = Editor::default();
                    load(&mut editor, &input, &ctx);
                    editor.zoom = zoom;
                    editor.settings.framing = framing;
                    let pixels = editor.loaded.as_ref().unwrap().mono.clone();
                    let mut view = None;
                    let mut frame = |size, events| {
                        ctx.run_ui(
                            egui::RawInput {
                                screen_rect: Some(egui::Rect::from_min_size(
                                    egui::Pos2::ZERO,
                                    size,
                                )),
                                events,
                                ..Default::default()
                            },
                            |ui| {
                                egui::CentralPanel::default().show(ui, |ui| {
                                    view = Some(editor.preview_views(ui));
                                });
                            },
                        )
                    };
                    let large = egui::vec2(2000.0, 2000.0);
                    frame(large, vec![]).drop_without_applying_deltas();
                    let rendered = frame(large, vec![]);
                    let images: Vec<_> = rendered
                        .shapes
                        .iter()
                        .filter_map(|shape| match &shape.shape {
                            egui::Shape::Rect(rect)
                                if rect.fill_texture_id() != egui::TextureId::default() =>
                            {
                                Some(rect.rect)
                            }
                            _ => None,
                        })
                        .collect();
                    assert_eq!(images.len(), 2);
                    let expected =
                        egui::vec2(WIDTH as f32, HEIGHT as f32) * (zoom as f32 / pixels_per_point);
                    for rect in &images {
                        assert!((rect.size() - expected).length() < 1.0);
                    }
                    assert!(images[0].bottom() < images[1].top());
                    assert_eq!(images[0].left(), images[1].left());
                    rendered.drop_without_applying_deltas();

                    let small = egui::vec2(300.0, 200.0);
                    frame(small, vec![]).drop_without_applying_deltas();
                    frame(
                        small,
                        vec![
                            // Over the card label, not the wheel-zoom crop frame.
                            egui::Event::PointerMoved(egui::pos2(30.0, 25.0)),
                            egui::Event::MouseWheel {
                                unit: egui::MouseWheelUnit::Point,
                                delta: egui::vec2(-2000.0, -2000.0),
                                phase: egui::TouchPhase::Move,
                                source: egui::MouseWheelSource::Wheel,
                                modifiers: egui::Modifiers::NONE,
                            },
                        ],
                    )
                    .drop_without_applying_deltas();
                    let view = view.unwrap();
                    assert!(view.content_size.x >= expected.x);
                    assert!(view.content_size.y >= expected.y * 2.0);
                    assert!(view.state.clamped_offset().y > 0.0);
                    if expected.x > view.inner_rect.width() {
                        assert!(view.state.clamped_offset().x > 0.0);
                    }
                    assert_eq!(editor.crop, Crop::default());
                    assert_eq!(editor.loaded.as_ref().unwrap().mono, pixels);
                    editor.save_selection(Some(&output)).unwrap();
                    assert_eq!(&image::open(&output).unwrap().into_luma8(), pixels.pixels());
                }
            }
        }
    }

    #[test]
    fn crop_editor_drag_and_wheel_do_not_scroll_the_surrounding_view() {
        fn frame(editor: &mut Editor, ctx: &egui::Context, events: Vec<egui::Event>) -> egui::Vec2 {
            let mut offset = egui::Vec2::ZERO;
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(600.0, 400.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        offset = editor.preview_views(ui).state.clamped_offset();
                    });
                },
            );
            output.drop_without_applying_deltas();
            offset
        }
        let ctx = egui::Context::default();
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("input.bmp");
        std::fs::write(
            &input,
            include_bytes!("../tests/fixtures/magic-numbers.bmp"),
        )
        .unwrap();
        let mut editor = Editor::default();
        load(&mut editor, &input, &ctx);
        editor.settings.framing = Framing::Crop;
        editor.zoom = 1;
        editor.crop.zoom = 2.0;
        frame(
            &mut editor,
            &ctx,
            vec![egui::Event::PointerMoved(egui::pos2(100.0, 100.0))],
        );
        let offset = frame(
            &mut editor,
            &ctx,
            vec![egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, 20.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(editor.crop.zoom > 2.0);
        assert_eq!(offset, egui::Vec2::ZERO);
        frame(
            &mut editor,
            &ctx,
            vec![egui::Event::PointerButton {
                pos: egui::pos2(100.0, 100.0),
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        let before = editor.crop;
        let offset = frame(
            &mut editor,
            &ctx,
            vec![egui::Event::PointerMoved(egui::pos2(140.0, 120.0))],
        );
        assert!(editor.crop.center_x < before.center_x && editor.crop.center_y < before.center_y);
        assert_eq!(offset, egui::Vec2::ZERO);
        frame(
            &mut editor,
            &ctx,
            vec![
                egui::Event::PointerButton {
                    pos: egui::pos2(140.0, 120.0),
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerMoved(egui::pos2(100.0, 320.0)),
            ],
        );
        let zoom = editor.crop.zoom;
        let offset = frame(
            &mut editor,
            &ctx,
            vec![egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -50.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert_eq!(editor.crop.zoom, zoom);
        assert!(offset.y > 0.0);
    }

    #[test]
    fn crop_frame_supports_keyboard_zoom_and_pan_without_sliders() {
        fn frame(editor: &mut Editor, ctx: &egui::Context, events: Vec<egui::Event>) {
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(600.0, 1200.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| editor.source_view(ui, 1.0));
                },
            );
            output.drop_without_applying_deltas();
        }
        let ctx = egui::Context::default();
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("input.bmp");
        std::fs::write(
            &input,
            include_bytes!("../tests/fixtures/magic-numbers.bmp"),
        )
        .unwrap();
        let mut editor = Editor::default();
        load(&mut editor, &input, &ctx);
        editor.settings.framing = Framing::Crop;
        editor.crop.zoom = 2.0;
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        frame(&mut editor, &ctx, vec![]);
        frame(&mut editor, &ctx, vec![key(egui::Key::Tab)]);
        frame(&mut editor, &ctx, vec![]);
        let before = editor.crop;
        frame(
            &mut editor,
            &ctx,
            vec![
                key(egui::Key::ArrowRight),
                key(egui::Key::ArrowDown),
                key(egui::Key::Plus),
            ],
        );
        assert!(editor.crop.zoom > before.zoom);
        assert!(editor.crop.center_x < before.center_x);
        assert!(editor.crop.center_y < before.center_y);
        frame(&mut editor, &ctx, vec![key(egui::Key::Minus)]);
        assert!((editor.crop.zoom - before.zoom).abs() < 1e-10);
    }

    #[test]
    fn crop_coalesces_requests_rejects_stale_results_and_exports_displayed_pixels() {
        let ctx = egui::Context::default();
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("asymmetric.png");
        let output = directory.path().join("output.bmp");
        RgbImage::from_fn(1200, 720, |x, y| {
            image::Rgb(
                [if (400..800).contains(&x) && (120..360).contains(&y) {
                    0
                } else {
                    255
                }; 3],
            )
        })
        .save(&input)
        .unwrap();
        let mut editor = Editor::default();
        load(&mut editor, &input, &ctx);
        let before = editor.settings.clone();
        editor.settings.framing = Framing::Crop;
        editor.settings.algorithm = Algorithm::Threshold;
        editor.refresh(&before).unwrap();
        let displayed = editor.loaded.as_ref().unwrap().mono.clone();

        // Hold one request open so coalescing is deterministic, independent of CPU speed.
        let first = Crop {
            zoom: 2.0,
            ..Crop::default()
        };
        let (sender, receiver) = mpsc::sync_channel(1);
        editor.loaded.as_mut().unwrap().pending_crop = Some(PendingCrop {
            selection: first,
            receiver,
        });
        for step in 0..100 {
            editor.crop = Crop {
                center_x: 0.5,
                center_y: 1.0 / 3.0,
                zoom: 3.0 + f64::from(step) / 100.0,
            };
            editor.update_crop(&ctx).unwrap();
            assert_eq!(
                editor
                    .loaded
                    .as_ref()
                    .unwrap()
                    .pending_crop
                    .as_ref()
                    .unwrap()
                    .selection,
                first
            );
        }
        editor.crop = Crop {
            center_x: 0.5,
            center_y: 1.0 / 3.0,
            zoom: 3.0,
        };
        assert!(editor.crop_updating());
        editor.save_selection(Some(&output)).unwrap();
        assert_eq!(
            &image::open(&output).unwrap().into_luma8(),
            displayed.pixels()
        );

        sender
            .send(Ok(GrayImage::from_pixel(WIDTH, HEIGHT, image::Luma([255]))))
            .unwrap();
        editor.update_crop(&ctx).unwrap();
        let loaded = editor.loaded.as_ref().unwrap();
        assert_eq!(loaded.mono, displayed);
        assert_eq!(loaded.pending_crop.as_ref().unwrap().selection, editor.crop);

        // A completing crop must use current controls, not a worker's stale snapshot.
        let previous = editor.settings.clone();
        editor.settings.invert = true;
        editor.settings.gamma = 1.7;
        editor.refresh(&previous).unwrap();
        finish_crop(&mut editor, &ctx);
        assert!(!editor.crop_updating());
        let loaded = editor.loaded.as_ref().unwrap();
        assert!(loaded.pending_crop.is_none());
        let selected = loaded.prepared.source.prepare_crop(editor.crop).unwrap();
        assert!(selected.pixels().all(|p| p[0] == 0));
        assert_eq!(loaded.mono, editor.settings.render(&selected).unwrap());
        let cached = loaded.prepared.crop.as_ptr();
        let pixels = loaded.mono.clone();
        editor.zoom = 3;
        editor.update_crop(&ctx).unwrap();
        assert_eq!(
            editor.loaded.as_ref().unwrap().prepared.crop.as_ptr(),
            cached
        );
        assert_eq!(editor.loaded.as_ref().unwrap().mono, pixels);
        editor.save_selection(Some(&output)).unwrap();
        let decoded = image::open(&output).unwrap().into_luma8();
        assert_eq!(&decoded, pixels.pixels());
        for (pixel, color) in decoded.pixels().zip(preview(&pixels).pixels) {
            let expected = if pixel[0] == 0 {
                [0, 0, 0, 255]
            } else {
                [0xd7, 0xd1, 0xca, 255]
            };
            assert_eq!(color.to_array(), expected);
        }
    }

    #[test]
    fn crop_survives_fit_toggle_but_reset_and_new_image_center_it() {
        let ctx = egui::Context::default();
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("input.bmp");
        std::fs::write(
            &input,
            include_bytes!("../tests/fixtures/magic-numbers.bmp"),
        )
        .unwrap();
        let mut editor = Editor::default();
        assert_eq!(editor.zoom, 2);
        load(&mut editor, &input, &ctx);
        editor.crop = Crop {
            center_x: 0.4,
            center_y: 0.3,
            zoom: 4.0,
        };
        let before = editor.settings.clone();
        editor.settings.framing = Framing::Crop;
        editor.settings.brightness = 0.2;
        editor.settings.serpentine = true;
        editor.settings.sharpen = true;
        editor.refresh(&before).unwrap();
        editor.update_crop(&ctx).unwrap();
        finish_crop(&mut editor, &ctx);
        let selection = editor.crop;
        let cached = editor.loaded.as_ref().unwrap().prepared.crop.as_ptr();
        for framing in [Framing::Fit, Framing::Crop] {
            let before = editor.settings.clone();
            editor.settings.framing = framing;
            editor.refresh(&before).unwrap();
            editor.update_crop(&ctx).unwrap();
            assert_eq!(editor.crop, selection);
            assert_eq!(editor.settings.brightness, 0.2);
            assert_eq!(
                editor.loaded.as_ref().unwrap().prepared.crop.as_ptr(),
                cached
            );
            assert!(editor.loaded.as_ref().unwrap().pending_crop.is_none());
        }
        let before = editor.settings.clone();
        editor.zoom = 3;
        editor.reset();
        editor.refresh(&before).unwrap();
        assert_eq!(editor.settings, Settings::default());
        assert_eq!(editor.zoom, 2);
        assert_eq!(editor.crop, Crop::default());
        let loaded = editor.loaded.as_ref().unwrap();
        assert_eq!(
            loaded.mono,
            loaded
                .prepared
                .source
                .convert(&Settings::default())
                .unwrap()
        );

        let before = editor.settings.clone();
        editor.settings.framing = Framing::Crop;
        editor.refresh(&before).unwrap();
        editor.update_crop(&ctx).unwrap();
        finish_crop(&mut editor, &ctx);
        assert_eq!(editor.loaded.as_ref().unwrap().cached_crop, Crop::default());

        // Loading a replacement drops the old crop receiver; no old-source result can install.
        let (sender, receiver) = mpsc::sync_channel(1);
        editor.crop = selection;
        editor.loaded.as_mut().unwrap().pending_crop = Some(PendingCrop {
            selection,
            receiver,
        });
        editor.settings.gamma = 1.5;
        load(&mut editor, &input, &ctx);
        assert!(sender.send(Ok(GrayImage::new(WIDTH, HEIGHT))).is_err());
        assert_eq!(editor.crop, Crop::default());
        assert_eq!(editor.settings.gamma, 1.5);
        assert!(editor.loaded.as_ref().unwrap().pending_crop.is_none());
        assert_eq!(
            editor.loaded.as_ref().unwrap().mono,
            editor
                .loaded
                .as_ref()
                .unwrap()
                .prepared
                .source
                .convert(&editor.settings)
                .unwrap()
        );
    }

    #[test]
    #[ignore = "manual crop timings on a generated 3840×2160 input"]
    fn large_image_crop_timings() {
        use std::time::Instant;
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("large.png");
        RgbImage::from_fn(3840, 2160, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8])
        })
        .save(&input)
        .unwrap();
        let source = Source::open(&input).unwrap();
        for zoom in [1.0, 2.0, 16.0] {
            let start = Instant::now();
            source
                .prepare_crop(Crop {
                    zoom,
                    ..Crop::default()
                })
                .unwrap();
            eprintln!("3840×2160 crop zoom {zoom}: {:?}", start.elapsed());
        }
        let ctx = egui::Context::default();
        let mut editor = Editor::default();
        load(&mut editor, &input, &ctx);
        editor.settings.framing = Framing::Crop;
        editor.crop.zoom = 2.0;
        editor.update_crop(&ctx).unwrap();
        let start = Instant::now();
        for step in 0..200 {
            editor.crop.center_x = 0.4 + f64::from(step) / 2000.0;
            editor.update_crop(&ctx).unwrap();
        }
        eprintln!(
            "200 UI crop-request updates while worker runs: {:?}",
            start.elapsed()
        );
        while editor.crop_updating() {
            finish_crop(&mut editor, &ctx);
        }
        assert_eq!(editor.loaded.as_ref().unwrap().cached_crop, editor.crop);
    }

    #[test]
    #[ignore = "manual stage timings; set OFFIMG_BENCH_IMAGE to a representative wallpaper"]
    fn image_loading_timings() {
        use std::time::Instant;

        let path = std::env::var_os("OFFIMG_BENCH_IMAGE").expect("set OFFIMG_BENCH_IMAGE");
        let start = Instant::now();
        let source = Source::open(Path::new(&path)).unwrap();
        eprintln!(
            "decode/orient/composite {:?}: {:?}",
            source.image().dimensions(),
            start.elapsed()
        );
        for framing in [Framing::Fit, Framing::Crop, Framing::Fit, Framing::Crop] {
            let start = Instant::now();
            let gray = source.prepare(framing);
            eprintln!("full-source {framing} prepare: {:?}", start.elapsed());
            let start = Instant::now();
            let mono = Settings::default().render(&gray).unwrap();
            let ctx = egui::Context::default();
            let _texture = ctx.load_texture("result", preview(&mono), TextureOptions::NEAREST);
            eprintln!("cached render/texture: {:?}", start.elapsed());
        }
        let start = Instant::now();
        let thumbnail = image::imageops::thumbnail(source.image(), WIDTH, HEIGHT);
        eprintln!("thumbnail: {:?}", start.elapsed());
        let start = Instant::now();
        let prepared = Prepared {
            fit: source.prepare(Framing::Fit),
            crop: source.prepare(Framing::Crop),
            source: Arc::new(source),
            thumbnail,
        };
        eprintln!("both framing caches: {:?}", start.elapsed());
        let ctx = egui::Context::default();
        let mut editor = Editor::default();
        let start = Instant::now();
        editor.install(PathBuf::from(path), prepared, &ctx).unwrap();
        eprintln!("UI install/render/textures: {:?}", start.elapsed());
        for framing in [Framing::Crop, Framing::Fit, Framing::Crop, Framing::Fit] {
            let previous = editor.settings.clone();
            editor.settings.framing = framing;
            let start = Instant::now();
            editor.refresh(&previous).unwrap();
            eprintln!("cached {framing} render/texture: {:?}", start.elapsed());
        }
    }

    #[test]
    fn gui_preview_export_cache_reset_and_failures() {
        let ctx = egui::Context::default();
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("input.png");
        let output = directory.path().join("output.bmp");
        image::RgbImage::from_fn(320, 200, |x, y| image::Rgb([((x + y) % 256) as u8; 3]))
            .save(&input)
            .unwrap();
        let mut editor = Editor::default();
        load(&mut editor, &input, &ctx);
        let cached = editor.loaded.as_ref().unwrap().prepared.fit.as_ptr();
        let before = editor.settings.clone();
        editor.settings.gamma = 1.5;
        editor.settings.invert = true;
        let start = std::time::Instant::now();
        editor.refresh(&before).unwrap();
        eprintln!(
            "cached GUI tone/dither/texture update: {:?}",
            start.elapsed()
        );
        assert_eq!(
            editor.loaded.as_ref().unwrap().prepared.fit.as_ptr(),
            cached
        );
        editor.save_selection(Some(&output)).unwrap();
        let loaded = editor.loaded.as_ref().unwrap();
        let decoded = image::open(&output).unwrap().into_luma8();
        assert_eq!(&decoded, loaded.mono.pixels());
        let texture = preview(&loaded.mono);
        for (pixel, color) in decoded.pixels().zip(texture.pixels) {
            let expected = if pixel[0] == 0 {
                [0, 0, 0, 255]
            } else {
                [0xd7, 0xd1, 0xca, 255]
            };
            assert_eq!(color.to_array(), expected);
        }
        let old_mono = loaded.mono.clone();
        load(&mut editor, &directory.path().join("missing"), &ctx);
        assert!(editor.error.as_ref().unwrap().contains("Cannot load"));
        assert_eq!(editor.loaded.as_ref().unwrap().mono, old_mono);
        assert!(editor.save_selection(Some(&input)).is_err());
        assert_eq!(image::open(&output).unwrap().into_luma8(), decoded);
        assert!(
            editor
                .save_selection(Some(&directory.path().join("missing/output.bmp")))
                .is_err()
        );
        assert_eq!(editor.loaded.as_ref().unwrap().mono, old_mono);
        let previous = editor.settings.clone();
        editor.settings.framing = Framing::Crop;
        editor.refresh(&previous).unwrap();
        assert_eq!(
            editor.loaded.as_ref().unwrap().prepared.crop,
            editor
                .loaded
                .as_ref()
                .unwrap()
                .prepared
                .source
                .prepare(Framing::Crop)
        );
        let previous = editor.settings.clone();
        editor.settings = Settings::default();
        editor.refresh(&previous).unwrap();
        let loaded = editor.loaded.as_ref().unwrap();
        assert_eq!(
            loaded.mono,
            loaded
                .prepared
                .source
                .convert(&Settings::default())
                .unwrap()
        );
    }

    #[test]
    fn new_algorithms_match_crop_tone_preview_and_export_at_every_preview_zoom() {
        let ctx = egui::Context::default();
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("gradient.png");
        let output = directory.path().join("output.bmp");
        RgbImage::from_fn(320, 200, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8])
        })
        .save(&input)
        .unwrap();
        let mut editor = Editor::default();
        load(&mut editor, &input, &ctx);
        editor.settings.framing = Framing::Crop;
        editor.crop = Crop {
            center_x: 0.4,
            center_y: 0.6,
            zoom: 2.0,
        };
        editor.update_crop(&ctx).unwrap();
        finish_crop(&mut editor, &ctx);
        let selected = editor
            .loaded
            .as_ref()
            .unwrap()
            .prepared
            .source
            .prepare_crop(editor.crop)
            .unwrap();
        let cached = editor.loaded.as_ref().unwrap().prepared.crop.as_ptr();
        for algorithm in Algorithm::ALL {
            let previous = editor.settings.clone();
            editor.settings.algorithm = algorithm;
            editor.settings.brightness = -0.1;
            editor.settings.contrast = 1.3;
            editor.settings.gamma = 1.7;
            editor.settings.invert = true;
            editor.settings.serpentine = true;
            editor.settings.sharpen = true;
            editor.refresh(&previous).unwrap();
            finish_render(&mut editor);
            let expected = editor.settings.render(&selected).unwrap();
            for zoom in 1..=3 {
                editor.zoom = zoom;
                editor.update_crop(&ctx).unwrap();
                editor.refresh(&editor.settings.clone()).unwrap();
                editor.save_selection(Some(&output)).unwrap();
                let loaded = editor.loaded.as_ref().unwrap();
                assert_eq!(loaded.prepared.crop.as_ptr(), cached);
                assert_eq!(loaded.mono, expected, "{algorithm}, zoom {zoom}");
                let decoded = image::open(&output).unwrap().into_luma8();
                assert_eq!(&decoded, expected.pixels());
                for (pixel, color) in decoded.pixels().zip(preview(&loaded.mono).pixels) {
                    let expected_color = if pixel[0] == 0 {
                        [0, 0, 0, 255]
                    } else {
                        [0xd7, 0xd1, 0xca, 255]
                    };
                    assert_eq!(color.to_array(), expected_color);
                }
            }
        }
    }

    #[test]
    #[ignore = "manual cached 400×240 render/texture timings; no desktop required"]
    fn dithering_switch_timings() {
        let ctx = egui::Context::default();
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("gradient.png");
        RgbImage::from_fn(WIDTH, HEIGHT, |x, y| {
            image::Rgb([((x * 17 + y * 31) % 256) as u8; 3])
        })
        .save(&input)
        .unwrap();
        let mut editor = Editor::default();
        load(&mut editor, &input, &ctx);
        for algorithm in Algorithm::ALL {
            editor.settings.algorithm = algorithm;
            let gray = editor
                .loaded
                .as_ref()
                .unwrap()
                .prepared
                .gray(editor.settings.framing)
                .clone();
            let mono = editor.settings.render(&gray).unwrap();
            editor.install_render(mono);
            let start = std::time::Instant::now();
            let runs = if algorithm == Algorithm::Dbs { 3 } else { 20 };
            for _ in 0..runs {
                let mono = editor.settings.render(&gray).unwrap();
                editor.install_render(mono);
            }
            eprintln!(
                "{algorithm}: {:?} mean cached render/texture ({runs} runs)",
                start.elapsed() / runs
            );
        }
        editor.settings.algorithm = Algorithm::FloydSteinberg;
        editor.settings.sharpen = true;
        editor.settings.serpentine = true;
        let gray = editor.loaded.as_ref().unwrap().prepared.fit.clone();
        let start = std::time::Instant::now();
        for _ in 0..20 {
            let mono = editor.settings.render(&gray).unwrap();
            editor.install_render(mono);
        }
        eprintln!(
            "floyd-steinberg + sharpen + serpentine: {:?} mean render/texture (20 runs)",
            start.elapsed() / 20
        );
    }

    #[test]
    fn dbs_coalesces_controls_rejects_stale_results_and_exports_displayed_preview() {
        let ctx = egui::Context::default();
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("input.bmp");
        let output = directory.path().join("output.bmp");
        std::fs::write(
            &input,
            include_bytes!("../tests/fixtures/magic-numbers.bmp"),
        )
        .unwrap();
        let mut editor = Editor::default();
        load(&mut editor, &input, &ctx);
        let displayed = editor.loaded.as_ref().unwrap().mono.clone();
        let (sender, receiver) = mpsc::sync_channel(1);
        let obsolete_revision = editor.render_revision;
        editor.pending_render = Some(PendingRender {
            revision: obsolete_revision,
            receiver,
        });
        let start = std::time::Instant::now();
        for step in 0..100 {
            let previous = editor.settings.clone();
            editor.settings.algorithm = Algorithm::Dbs;
            editor.settings.gamma = 1.0 + step as f32 / 100.0;
            editor.refresh(&previous).unwrap();
            assert_eq!(
                editor.pending_render.as_ref().unwrap().revision,
                obsolete_revision
            );
        }
        eprintln!("100 coalesced DBS control updates: {:?}", start.elapsed());
        assert!(editor.render_updating());
        editor.save_selection(Some(&output)).unwrap();
        assert_eq!(
            &image::open(&output).unwrap().into_luma8(),
            displayed.pixels()
        );
        sender
            .send(Ok(MonoImage::from_fn(WIDTH, HEIGHT, |_, _| true)))
            .unwrap();
        editor.poll_render().unwrap();
        assert_eq!(editor.loaded.as_ref().unwrap().mono, displayed);
        assert_eq!(
            editor.pending_render.as_ref().unwrap().revision,
            editor.render_revision
        );
        finish_render(&mut editor);
        assert!(!editor.render_updating());
        let loaded = editor.loaded.as_ref().unwrap();
        assert_eq!(
            loaded.mono,
            editor.settings.render(&loaded.prepared.fit).unwrap()
        );

        // Completing a new crop invalidates work for the earlier cached framing.
        let (sender, receiver) = mpsc::sync_channel(1);
        editor.pending_render = Some(PendingRender {
            revision: editor.render_revision,
            receiver,
        });
        let previous = editor.settings.clone();
        editor.settings.framing = Framing::Crop;
        editor.crop.zoom = 2.0;
        editor.refresh(&previous).unwrap();
        editor.update_crop(&ctx).unwrap();
        finish_crop(&mut editor, &ctx);
        sender
            .send(Ok(MonoImage::from_fn(WIDTH, HEIGHT, |_, _| true)))
            .unwrap();
        editor.poll_render().unwrap();
        assert_eq!(
            editor.pending_render.as_ref().unwrap().revision,
            editor.render_revision
        );
        finish_render(&mut editor);
        let loaded = editor.loaded.as_ref().unwrap();
        assert_eq!(
            loaded.mono,
            editor
                .settings
                .render(&loaded.prepared.source.prepare_crop(editor.crop).unwrap())
                .unwrap()
        );

        // Switching back to a fast algorithm cannot be overwritten by old DBS work.
        let (sender, receiver) = mpsc::sync_channel(1);
        editor.pending_render = Some(PendingRender {
            revision: editor.render_revision,
            receiver,
        });
        let previous = editor.settings.clone();
        editor.settings.algorithm = Algorithm::Bayer;
        editor.refresh(&previous).unwrap();
        let fast = editor.loaded.as_ref().unwrap().mono.clone();
        sender.send(Ok(displayed)).unwrap();
        editor.poll_render().unwrap();
        assert_eq!(editor.loaded.as_ref().unwrap().mono, fast);
        assert!(editor.pending_render.is_none());

        // Replacement sources invalidate prior work, even with identical controls.
        editor.settings.algorithm = Algorithm::Dbs;
        editor.settings.serpentine = true;
        editor.settings.sharpen = true;
        let (sender, receiver) = mpsc::sync_channel(1);
        editor.pending_render = Some(PendingRender {
            revision: editor.render_revision,
            receiver,
        });
        load(&mut editor, &input, &ctx);
        let seed = editor.loaded.as_ref().unwrap().mono.clone();
        let initial = Settings {
            algorithm: Algorithm::FloydSteinberg,
            serpentine: false,
            ..editor.settings.clone()
        };
        assert_eq!(
            seed,
            initial
                .render(
                    editor
                        .loaded
                        .as_ref()
                        .unwrap()
                        .prepared
                        .gray(initial.framing)
                )
                .unwrap()
        );
        sender
            .send(Ok(MonoImage::from_fn(WIDTH, HEIGHT, |_, _| true)))
            .unwrap();
        editor.poll_render().unwrap();
        assert_eq!(editor.loaded.as_ref().unwrap().mono, seed);
        finish_render(&mut editor);

        // A disconnected current worker fails once and does not retry forever.
        let (sender, receiver) = mpsc::sync_channel(1);
        editor.pending_render = Some(PendingRender {
            revision: editor.render_revision,
            receiver,
        });
        drop(sender);
        assert!(
            editor
                .poll_render()
                .unwrap_err()
                .to_string()
                .contains("stopped unexpectedly")
        );
        assert!(editor.pending_render.is_none());
        let (sender, receiver) = mpsc::sync_channel(1);
        editor.pending_render = Some(PendingRender {
            revision: editor.render_revision,
            receiver,
        });
        drop(editor);
        assert!(sender.send(Err("closed".into())).is_err());
    }

    #[test]
    fn pending_load_retains_preview_uses_latest_settings_and_recovers() {
        let ctx = egui::Context::default();
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("input.bmp");
        std::fs::write(
            &input,
            include_bytes!("../tests/fixtures/magic-numbers.bmp"),
        )
        .unwrap();
        let mut editor = Editor::default();
        load(&mut editor, &input, &ctx);
        let old_texture = editor.loaded.as_ref().unwrap().result_texture.id();
        let old_pixels = editor.loaded.as_ref().unwrap().mono.clone();

        let (sender, receiver) = mpsc::sync_channel(1);
        editor.pending = Some(Pending {
            path: input.clone(),
            receiver,
        });
        editor.poll_load(&ctx);
        assert!(editor.pending.is_some());
        assert_eq!(
            editor.loaded.as_ref().unwrap().result_texture.id(),
            old_texture
        );
        assert_eq!(editor.loaded.as_ref().unwrap().mono, old_pixels);
        assert!(editor.open(&input, &ctx).is_err());

        let previous = editor.settings.clone();
        editor.settings.gamma = 1.7;
        editor.settings.invert = true;
        editor.settings.framing = Framing::Crop;
        editor.refresh(&previous).unwrap();
        sender
            .send(Ok(Prepared::open(&input).unwrap()))
            .unwrap_or_else(|_| panic!("receiver dropped"));
        editor.poll_load(&ctx);
        assert!(editor.pending.is_none());
        let loaded = editor.loaded.as_ref().unwrap();
        assert_eq!(
            loaded.mono,
            loaded.prepared.source.convert(&editor.settings).unwrap()
        );
        assert!(editor.error.is_none());
        let texture = loaded.result_texture.id();
        let pixels = loaded.mono.clone();

        // An oversized real decoder input must follow the same failure/recovery path.
        let oversized = directory.path().join("oversized.bmp");
        let mut bytes = include_bytes!("../tests/fixtures/magic-numbers.bmp").to_vec();
        bytes[18..22].copy_from_slice(&(crate::pipeline::MAX_DIMENSION + 1).to_le_bytes());
        std::fs::write(&oversized, bytes).unwrap();
        load(&mut editor, &oversized, &ctx);
        assert!(editor.error.as_ref().unwrap().contains("resize it first"));
        assert_eq!(editor.loaded.as_ref().unwrap().mono, pixels);
        assert_eq!(editor.loaded.as_ref().unwrap().result_texture.id(), texture);

        let (sender, receiver) = mpsc::sync_channel(1);
        editor.pending = Some(Pending {
            path: input.clone(),
            receiver,
        });
        drop(sender);
        editor.poll_load(&ctx);
        assert!(editor.pending.is_none());
        assert!(
            editor
                .error
                .as_ref()
                .unwrap()
                .contains("stopped unexpectedly")
        );
        load(&mut editor, &input, &ctx);
        assert!(editor.error.is_none());
        assert_eq!(editor.loaded.as_ref().unwrap().mono, pixels);

        // Dropping an editor with an unfinished request does not join the worker.
        let (sender, receiver) = mpsc::sync_channel(1);
        editor.pending = Some(Pending {
            path: input,
            receiver,
        });
        drop(editor);
        assert!(sender.send(Err("closed".into())).is_err());
    }

    #[test]
    fn prepared_caches_match_original_for_tiny_alpha_and_line_art_inputs() {
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("input.png");
        for (width, height) in [(1, 1), (3, 7), (800, 240), (240, 800)] {
            image::RgbaImage::from_fn(width, height, |x, y| {
                image::Rgba([
                    if (x + y) % 2 == 0 { 0 } else { 255 },
                    0,
                    0,
                    (x % 256) as u8,
                ])
            })
            .save(&input)
            .unwrap();
            let prepared = Prepared::open(&input).unwrap();
            assert_eq!(prepared.source.image().dimensions(), (width, height));
            assert!(prepared.thumbnail.width() <= WIDTH && prepared.thumbnail.height() <= HEIGHT);
            for framing in [Framing::Fit, Framing::Crop] {
                assert_eq!(prepared.gray(framing), &prepared.source.prepare(framing));
                assert_eq!(prepared.gray(framing).len(), (WIDTH * HEIGHT) as usize);
            }
        }
    }

    #[test]
    fn native_save_selection_cancellation_replacement_and_failures() {
        use std::{fs, os::unix::fs::symlink};

        let ctx = egui::Context::default();
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("input.bmp");
        let output = directory.path().join("output.bmp");
        fs::write(
            &input,
            include_bytes!("../tests/fixtures/magic-numbers.bmp"),
        )
        .unwrap();
        fs::write(&output, b"keep this").unwrap();
        let mut editor = Editor::default();
        load(&mut editor, &input, &ctx);
        let previous = editor.settings.clone();
        editor.settings.invert = true;
        editor.refresh(&previous).unwrap();
        let mono = editor.loaded.as_ref().unwrap().mono.clone();
        let texture = editor.loaded.as_ref().unwrap().result_texture.id();

        editor.save_selection(None).unwrap();
        assert_eq!(fs::read(&output).unwrap(), b"keep this");
        assert_eq!(editor.loaded.as_ref().unwrap().mono, mono);
        assert_eq!(editor.loaded.as_ref().unwrap().result_texture.id(), texture);

        editor.save_selection(Some(&output)).unwrap();
        assert_eq!(&image::open(&output).unwrap().into_luma8(), mono.pixels());
        let exported = fs::read(&output).unwrap();

        let sym = directory.path().join("symlink.bmp");
        let hard = directory.path().join("hardlink.bmp");
        symlink(&input, &sym).unwrap();
        fs::hard_link(&input, &hard).unwrap();
        for path in [&input, &sym, &hard] {
            assert!(editor.save_selection(Some(path)).is_err());
            assert_eq!(
                fs::read(&input).unwrap(),
                include_bytes!("../tests/fixtures/magic-numbers.bmp")
            );
        }
        assert_eq!(editor.loaded.as_ref().unwrap().mono, mono);

        // Force an encoder failure after the temporary file has been created.
        editor.loaded.as_mut().unwrap().mono = MonoImage::from_fn(1, 1, |_, _| true);
        assert!(editor.save_selection(Some(&output)).is_err());
        assert_eq!(fs::read(&output).unwrap(), exported);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 4);
    }
}
