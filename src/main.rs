#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod engine;

use eframe::egui;
use engine::{Loader, Log, McVersion, Settings};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

struct App {
    s: Settings,
    versions: Arc<Mutex<Vec<McVersion>>>,
    logs: Arc<Mutex<Vec<String>>>,
    busy: Arc<AtomicBool>,
}

fn make_log(logs: Arc<Mutex<Vec<String>>>, ctx: egui::Context) -> Log {
    Arc::new(move |s: String| {
        let mut l = logs.lock().unwrap();
        l.push(s);
        if l.len() > 300 {
            l.drain(0..100);
        }
        drop(l);
        ctx.request_repaint();
    })
}

impl App {
    fn new(cc: &eframe::CreationContext) -> Self {
        let versions = Arc::new(Mutex::new(vec![]));
        let logs = Arc::new(Mutex::new(vec![]));
        let log = make_log(logs.clone(), cc.egui_ctx.clone());
        let v = versions.clone();
        thread::spawn(move || match engine::mc_versions() {
            Ok(list) => *v.lock().unwrap() = list,
            Err(e) => log(format!("Не вдалося отримати список версій: {e:#}")),
        });
        Self { s: Settings::load(), versions, logs, busy: Arc::new(AtomicBool::new(false)) }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _f: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("Kubyk Launcher");
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.label("Нік:");
                ui.text_edit_singleline(&mut self.s.username);
            });

            let show_snap = self.s.show_snap;
            {
                let vers = self.versions.lock().unwrap();
                egui::ComboBox::from_label("Версія")
                    .selected_text(self.s.mc_version.clone())
                    .show_ui(ui, |ui| {
                        egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                            for v in vers.iter().filter(|v| show_snap || v.kind == "release") {
                                ui.selectable_value(&mut self.s.mc_version, v.id.clone(), &v.id);
                            }
                        });
                    });
            }
            ui.checkbox(&mut self.s.show_snap, "Показувати снапшоти / старі альфи");

            ui.horizontal(|ui| {
                ui.label("Завантажувач:");
                for (l, n) in [
                    (Loader::Vanilla, "Vanilla"),
                    (Loader::Fabric, "Fabric"),
                    (Loader::Quilt, "Quilt"),
                    (Loader::Forge, "Forge"),
                ] {
                    ui.selectable_value(&mut self.s.loader, l, n);
                }
            });

            ui.add(egui::Slider::new(&mut self.s.ram_mb, 512..=8192).step_by(128.0).text("RAM, МБ"));
            ui.checkbox(&mut self.s.low_mem, "Режим малої пам'яті (Serial GC, C1) — для 1 ГБ");
            if self.s.loader == Loader::Fabric {
                ui.checkbox(&mut self.s.perf_mods, "Авто-встановлення Sodium, Lithium, FerriteCore, ModernFix");
            }

            ui.collapsing("Додатково", |ui| {
                ui.horizontal(|ui| {
                    ui.label("Java (порожньо = авто):");
                    ui.text_edit_singleline(&mut self.s.java_path);
                });
                ui.horizontal(|ui| {
                    ui.label("Свої JVM-аргументи:");
                    ui.text_edit_singleline(&mut self.s.extra_jvm);
                });
                ui.horizontal(|ui| {
                    ui.label("Сервер (host:port):");
                    ui.text_edit_singleline(&mut self.s.server);
                });
            });

            ui.add_space(6.0);
            let busy = self.busy.load(Ordering::SeqCst);
            if ui.add_enabled(!busy, egui::Button::new("  Грати  ")).clicked() {
                self.s.save();
                let mc = self.versions.lock().unwrap().iter().find(|v| v.id == self.s.mc_version).cloned();
                match mc {
                    None => self.logs.lock().unwrap().push("Версію не знайдено (список ще вантажиться?)".into()),
                    Some(mc) => {
                        self.busy.store(true, Ordering::SeqCst);
                        let (s, busy, log) =
                            (self.s.clone(), self.busy.clone(), make_log(self.logs.clone(), ctx.clone()));
                        thread::spawn(move || {
                            if let Err(e) = engine::run(&s, &mc, &log) {
                                log(format!("ПОМИЛКА: {e:#}"));
                            }
                            busy.store(false, Ordering::SeqCst);
                        });
                    }
                }
            }

            ui.separator();
            egui::ScrollArea::vertical().stick_to_bottom(true).show(ui, |ui| {
                for l in self.logs.lock().unwrap().iter() {
                    ui.label(egui::RichText::new(l).monospace().size(11.0));
                }
            });
        });
    }
}

fn main() -> eframe::Result<()> {
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([620.0, 560.0]),
        ..Default::default()
    };
    eframe::run_native("Kubyk Launcher", opts, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}
