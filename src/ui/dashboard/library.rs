use super::*;
use crate::ui::preview::{THUMB_H, THUMB_W, thumbnail};
use egui::{Align2, Rect, pos2, vec2};
use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    time::SystemTime,
};

#[derive(Default)]
pub(super) struct Library {
    entries: Vec<CaptureEntry>,
    games: BTreeSet<String>,
    visible: Vec<usize>,
    game: Option<String>,
    kind: CaptureTypeFilter,
    search: String,
    list: bool,
    scan: Option<mpsc::Receiver<(Vec<CaptureEntry>, BTreeSet<String>)>>,
    last_scan: Option<Instant>,
    cache: Thumbnails,
    delete: Option<PathBuf>,
    error: Option<String>,
}

#[derive(Default)]
struct Thumbnails {
    cache: HashMap<PathBuf, Cached>,
    requests: Option<mpsc::Sender<DecodeRequest>>,
    pending: Option<mpsc::Receiver<(PathBuf, SystemTime, Option<egui::ColorImage>)>>,
}
struct DecodeRequest {
    path: PathBuf,
    modified: SystemTime,
    reply: mpsc::Sender<(PathBuf, SystemTime, Option<egui::ColorImage>)>,
}

fn decoder(ctx: egui::Context) -> mpsc::Sender<DecodeRequest> {
    let (tx, rx) = mpsc::channel::<DecodeRequest>();
    std::thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        for DecodeRequest {
            path,
            modified,
            reply,
        } in rx
        {
            let image = runtime.block_on(async {
                let mut pixels = tokio::time::timeout(Duration::from_secs(3), thumbnail(&path))
                    .await
                    .ok()??;
                for pixel in pixels.as_chunks_mut::<4>().0 {
                    pixel.swap(0, 2);
                }
                Some(egui::ColorImage::from_rgba_unmultiplied(
                    [THUMB_W as usize, THUMB_H as usize],
                    &pixels,
                ))
            });
            if reply.send((path, modified, image)).is_err() {
                break;
            }
            ctx.request_repaint();
        }
    });
    tx
}

struct Cached {
    modified: SystemTime,
    last_used: Instant,
    texture: Option<egui::TextureHandle>,
}

impl Thumbnails {
    fn receive(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.pending else { return };
        match rx.try_recv() {
            Ok((path, modified, image)) => {
                if self.cache.len() >= 80
                    && let Some(first) = self
                        .cache
                        .iter()
                        .min_by_key(|(_, c)| c.last_used)
                        .map(|(key, _)| key.clone())
                {
                    self.cache.remove(&first);
                }
                let texture =
                    image.map(|i| ctx.load_texture("capture", i, egui::TextureOptions::LINEAR));
                self.cache.insert(
                    path,
                    Cached {
                        texture,
                        modified,
                        last_used: Instant::now(),
                    },
                );
            }
            Err(mpsc::TryRecvError::Empty) => return,
            Err(_) => {}
        }
        self.pending = None;
    }

    // Only one decoder in flight. The next request is chosen from the current
    // viewport, so a fast scroll cannot build up a queue of stale FFmpeg jobs.
    fn get(&mut self, ctx: &egui::Context, item: &CaptureEntry) -> Option<egui::TextureId> {
        if let Some(cached) = self.cache.get_mut(&item.path)
            && cached.modified == item.modified
        {
            cached.last_used = Instant::now();
            return cached.texture.as_ref().map(|t| t.id());
        }
        if self.pending.is_none() {
            let (tx, rx) = mpsc::channel();
            let worker = self.requests.get_or_insert_with(|| decoder(ctx.clone()));
            if worker
                .send(DecodeRequest {
                    path: item.path.clone(),
                    modified: item.modified,
                    reply: tx,
                })
                .is_ok()
            {
                self.pending = Some(rx);
            }
        }
        None
    }
}

impl FlareDashboardApp {
    pub(super) fn render_library(&mut self, ui: &mut egui::Ui) {
        let ready = matches!(
            self.state.status,
            BackendStatus::Ready {
                replay_active: true,
                ..
            }
        );
        let recording = matches!(
            self.state.status,
            BackendStatus::Ready {
                recording_active: true,
                ..
            }
        );
        let heading = |ui: &mut egui::Ui| {
            ui.label(RichText::new("Library").font(bold(24.)));
            ui.colored_label(
                if ready { ACCENT_GREEN } else { TEXT_SECONDARY },
                if ready {
                    "Replay ready"
                } else {
                    "Replay inactive"
                },
            );
        };
        let compact = ui.available_width() < 640.;
        if compact {
            ui.horizontal(heading);
        }
        ui.horizontal(|ui| {
            if !compact {
                heading(ui);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .button(if recording {
                        "Stop recording"
                    } else {
                        "Record"
                    })
                    .clicked()
                {
                    self.trigger(SimpleDashboardAction::ToggleRecording);
                }
                if ui
                    .add_enabled(
                        ready,
                        Button::new(RichText::new("Save replay").color(BG_BASE)).fill(ACCENT_FLARE),
                    )
                    .clicked()
                {
                    self.trigger(SimpleDashboardAction::SaveReplay);
                }
                if ui.button("Screenshot").clicked() {
                    self.trigger(SimpleDashboardAction::TakeScreenshot);
                }
            });
        });
        ui.add_space(4.);
        self.library.show(ui, &self.state.config.output_dir);
    }
}

impl Library {
    pub(super) fn refresh(&mut self) {
        self.last_scan = None;
    }

    fn filter(&mut self) {
        let q = self.search.trim().to_lowercase();
        self.visible = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                self.game.as_ref().is_none_or(|g| *g == c.game_name)
                    && match self.kind {
                        CaptureTypeFilter::All => true,
                        CaptureTypeFilter::Screenshots => c.kind.is_screenshot(),
                        CaptureTypeFilter::Videos => !c.kind.is_screenshot(),
                    }
                    && (q.is_empty()
                        || c.file_name.to_lowercase().contains(&q)
                        || c.game_name.to_lowercase().contains(&q))
            })
            .map(|(i, _)| i)
            .collect();
    }

    fn update(&mut self, ctx: &egui::Context, folder: &Path) {
        if let Some(rx) = &self.scan {
            match rx.try_recv() {
                Ok((items, games)) => {
                    self.entries = items;
                    self.games = games;
                    if self.game.as_ref().is_some_and(|g| !self.games.contains(g)) {
                        self.game = None;
                    }
                    self.filter();
                }
                Err(mpsc::TryRecvError::Empty) => return,
                Err(_) => self.error = Some("Could not load the library".into()),
            }
            self.scan = None;
            self.last_scan = Some(Instant::now());
        }
        let interval = Duration::from_secs(10);
        if let Some(t) = self.last_scan
            && t.elapsed() < interval
        {
            ctx.request_repaint_after(interval.saturating_sub(t.elapsed()));
            return;
        }
        let folder = folder.to_owned();
        let (tx, rx) = mpsc::channel();
        self.scan = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let entries = scan_captures(&folder);
            let games = entries.iter().map(|c| c.game_name.clone()).collect();
            let _ = tx.send((entries, games));
            ctx.request_repaint();
        });
    }

    fn show(&mut self, ui: &mut egui::Ui, folder: &Path) {
        self.update(ui.ctx(), folder);
        self.cache.receive(ui.ctx());
        let mut changed = false;
        let compact = ui.available_width() < 650.;
        let search = |ui: &mut egui::Ui, query: &mut String| {
            let width = if compact {
                ui.available_width()
            } else {
                (ui.available_width() - 510.).clamp(130., 320.)
            };
            ui.add(
                TextEdit::singleline(query)
                    .desired_width(width)
                    .hint_text("Search captures"),
            )
            .changed()
        };
        if compact {
            changed |= search(ui, &mut self.search);
        }
        ui.horizontal(|ui| {
            if !compact {
                changed |= search(ui, &mut self.search);
            }
            ComboBox::from_id_salt("game")
                .width(132.)
                .truncate()
                .selected_text(self.game.as_deref().unwrap_or("All games"))
                .show_ui(ui, |ui| {
                    changed |= ui
                        .selectable_value(&mut self.game, None, "All games")
                        .clicked();
                    for g in &self.games {
                        changed |= ui
                            .selectable_value(&mut self.game, Some(g.clone()), g)
                            .clicked();
                    }
                });
            ComboBox::from_id_salt("type")
                .width(112.)
                .selected_text(match self.kind {
                    CaptureTypeFilter::All => "All types",
                    CaptureTypeFilter::Videos => "Videos",
                    CaptureTypeFilter::Screenshots => "Screenshots",
                })
                .show_ui(ui, |ui| {
                    for (k, title) in [
                        (CaptureTypeFilter::All, "All types"),
                        (CaptureTypeFilter::Screenshots, "Screenshots"),
                        (CaptureTypeFilter::Videos, "Videos"),
                    ] {
                        changed |= ui.selectable_value(&mut self.kind, k, title).clicked();
                    }
                });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                for (list, glyph, label) in
                    [(true, "\u{ea37}", "List"), (false, "\u{e80a}", "Grid")]
                {
                    let (r, _) = ui.allocate_exact_size(vec2(32., 31.), Sense::hover());
                    if interaction(ui, r, label, label)
                        .on_hover_text(label)
                        .clicked()
                    {
                        self.list = list;
                    }
                    icon(
                        ui.painter(),
                        r.center(),
                        glyph,
                        16.,
                        if self.list == list {
                            ACCENT_FLARE
                        } else {
                            TEXT_SECONDARY
                        },
                    );
                }
                if ui.button("Refresh").clicked() {
                    self.refresh();
                    ui.ctx().request_repaint();
                }
            });
        });
        if changed {
            self.filter();
        }
        ui.add_space(5.);
        if let Some(error) = self.error.as_ref() {
            ui.colored_label(ACCENT_RED, error);
        }
        if self.visible.is_empty() {
            ui.vertical_centered(|ui| {
                ui.add_space(80.);
                if self.scan.is_some() {
                    ui.spinner();
                } else if self.entries.is_empty() {
                    ui.label(RichText::new("No captures yet").font(bold(19.)));
                    ui.colored_label(
                        TEXT_SECONDARY,
                        "Your screenshots and recordings will appear here.",
                    );
                    if ui.button("Open folder").clicked() {
                        open_capture_file(folder);
                    }
                } else {
                    ui.label("No matches. Try another game, type or search.");
                }
            });
        } else {
            let columns = if self.list {
                1
            } else {
                (ui.available_width() / 278.).floor().clamp(2., 8.) as usize
            };
            let width = (ui.available_width() - 14. - 14. * (columns - 1) as f32) / columns as f32;
            let height = if self.list {
                68.
            } else {
                width * 9. / 16. + 58.
            };
            let mut area = ScrollArea::vertical()
                .auto_shrink([false, false])
                .id_salt(("grid", self.list));
            if changed {
                area = area.vertical_scroll_offset(0.);
            }
            area.show_rows(
                ui,
                height,
                self.visible.len().div_ceil(columns),
                |ui, rows| {
                    for row in rows {
                        let (line, _) = ui.allocate_exact_size(
                            vec2(ui.available_width(), height),
                            Sense::hover(),
                        );
                        for col in 0..columns {
                            let Some(&i) = self.visible.get(row * columns + col) else {
                                break;
                            };
                            let tile = Rect::from_min_size(
                                line.min + vec2((width + 14.) * col as f32, 0.),
                                vec2(width, height),
                            );
                            if ui.is_rect_visible(tile)
                                && tile_ui(ui, tile, &self.entries[i], &mut self.cache, self.list)
                            {
                                self.delete = Some(self.entries[i].path.clone());
                            }
                        }
                    }
                },
            );
        }
        if let Some(path) = self.delete.clone() {
            let modal = egui::Modal::new(egui::Id::unique("delete")).show(ui.ctx(), |ui| {
                ui.set_width(360.);
                ui.label(RichText::new("Permanently delete this capture?").font(bold(17.)));
                ui.label(path.display().to_string());
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        self.delete = None;
                    }
                    if ui
                        .button(RichText::new("Delete").color(ACCENT_RED))
                        .clicked()
                    {
                        self.error = std::fs::remove_file(&path)
                            .err()
                            .map(|e| format!("Could not delete capture: {e}"));
                        self.delete = None;
                        self.scan = None;
                        self.refresh();
                        ui.ctx().request_repaint();
                    }
                });
            });
            if modal.should_close() {
                self.delete = None;
            }
        }
    }
}

fn tile_ui(
    ui: &mut egui::Ui,
    rect: Rect,
    item: &CaptureEntry,
    cache: &mut Thumbnails,
    list: bool,
) -> bool {
    let preview = if list {
        Rect::from_min_size(rect.min, vec2(112., 63.))
    } else {
        rect.with_max_y(rect.bottom() - 58.)
    };
    let p = ui.painter().clone();
    p.rect_filled(preview, 7, BG_CARD);
    if let Some(id) = cache.get(ui.ctx(), item) {
        egui::Image::from_texture((id, preview.size()))
            .corner_radius(7)
            .paint_at(ui, preview);
    } else {
        icon(
            &p,
            preview.center(),
            if item.kind.is_screenshot() {
                "\u{e722}"
            } else {
                "\u{e714}"
            },
            24.,
            TEXT_SECONDARY,
        );
    }
    let badge = Rect::from_center_size(preview.right_bottom() - vec2(33., 17.), vec2(52., 21.));
    p.rect_filled(badge, 4, Color32::from_black_alpha(190));
    p.text(
        badge.center(),
        Align2::CENTER_CENTER,
        item.kind.badge(),
        bold(11.),
        TEXT_PRIMARY,
    );
    let response = ui
        .interact(preview, ui.scope_id().with(&item.path), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(&item.file_name);
    if response.hovered() || response.has_focus() {
        p.rect_stroke(
            preview,
            7,
            Stroke::new(2., ACCENT_FLARE),
            egui::StrokeKind::Inside,
        );
    }
    if response.clicked() {
        open_capture_file(&item.path);
    }
    let mut delete = false;
    let mut actions = |ui: &mut egui::Ui| {
        if ui.button("Open").clicked() {
            open_capture_file(&item.path);
            ui.close();
        }
        if ui.button("Show in folder").clicked() {
            reveal_in_explorer(&item.path);
            ui.close();
        }
        if ui
            .button(RichText::new("Delete…").color(ACCENT_RED))
            .clicked()
        {
            delete = true;
            ui.close();
        }
    };
    response.context_menu(&mut actions);
    let info = if list {
        rect.with_min_x(preview.right() + 16.)
    } else {
        rect.with_min_y(preview.bottom())
    };
    let title = if list || item.game_name == "Main folder" {
        &item.file_name
    } else {
        &item.game_name
    };
    clipped_text(
        &p,
        info.with_max_y(info.top() + 31.)
            .with_max_x(rect.right() - 36.),
        title,
        bold(15.),
        TEXT_PRIMARY,
    );
    clipped_text(
        &p,
        info.with_min_y(info.top() + 25.),
        &format!(
            "{}  ·  {}",
            item.modified_label,
            format_bytes(item.size_bytes)
        ),
        font(13.),
        TEXT_SECONDARY,
    );
    let menu = Rect::from_center_size(pos2(rect.right() - 15., info.top() + 16.), vec2(30., 25.));
    let response = interaction(ui, menu, ("more", &item.path), "More options");
    icon(&p, menu.center(), "\u{e712}", 16., TEXT_SECONDARY);
    egui::Popup::menu(&response).show(actions);
    delete
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combines_game_kind_and_search_filters_in_scan_order() {
        let entries = [
            ("A", "First.mp4"),
            ("B", "First.avif"),
            ("A", "First.avif"),
            ("A", "Last.png"),
        ]
        .into_iter()
        .map(|(game, file)| CaptureEntry {
            path: PathBuf::from(game).join(file),
            file_name: file.into(),
            game_name: game.into(),
            kind: captures::CaptureKind::from_extension(file.split_once('.').unwrap().1).unwrap(),
            modified: SystemTime::UNIX_EPOCH,
            size_bytes: 0,
            modified_label: String::new(),
        })
        .collect();
        let mut library = Library {
            entries,
            game: Some("A".into()),
            kind: CaptureTypeFilter::Screenshots,
            search: " FIRST ".into(),
            ..Default::default()
        };
        library.filter();
        assert_eq!(library.visible, [2]);
        library.search.clear();
        library.filter();
        assert_eq!(library.visible, [2, 3]);
        library.kind = CaptureTypeFilter::Videos;
        library.filter();
        assert_eq!(library.visible, [0]);
    }
}
