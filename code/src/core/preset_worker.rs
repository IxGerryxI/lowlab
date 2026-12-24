//! Background worker for user Develop & Export preset TOML I/O
//! (`$XDG_CONFIG_HOME/lowlab/presets/` and `$XDG_CONFIG_HOME/lowlab/export-presets/`).
//!
//! Keeps disk scanning, atomic saves, and file deletion strictly off the egui
//! UI thread (AGENTS.md Concurrency & State).

use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;

use crate::core::export_presets::{self, ExportPresetDefinition, ExportPresetValues};
use crate::core::ir_profiles::{self, IrProfileDefinition, IrProfileSaveInput};
use crate::core::presets::{self, PresetDefinition};
use crate::core::sidecar::{ColorGradingState, EffectsState};

enum Request {
    LoadAll,
    Save {
        name: String,
        color: Box<ColorGradingState>,
        effects: Box<EffectsState>,
    },
    Delete {
        id: String,
        path: PathBuf,
    },
    LoadExportPresets,
    SaveExportPreset {
        name: String,
        values: ExportPresetValues,
        existing: Option<(String, PathBuf)>,
    },
    DeleteExportPreset {
        id: String,
        path: PathBuf,
    },
    LoadIrProfiles,
    SaveIrProfile {
        input: Box<IrProfileSaveInput>,
    },
    DeleteIrProfile {
        id: String,
        path: PathBuf,
    },
    Shutdown,
}

#[derive(Debug)]
pub enum PresetUpdate {
    Loaded {
        presets: Vec<PresetDefinition>,
        warning: Option<String>,
    },
    Saved(Result<Box<PresetDefinition>, String>),
    Deleted {
        id: String,
        result: Result<(), String>,
    },
    ExportPresetsLoaded {
        presets: Vec<ExportPresetDefinition>,
        warning: Option<String>,
    },
    ExportPresetSaved(Result<Box<ExportPresetDefinition>, String>),
    ExportPresetDeleted {
        id: String,
        result: Result<(), String>,
    },
    IrProfilesLoaded {
        profiles: Vec<IrProfileDefinition>,
        warning: Option<String>,
    },
    IrProfileSaved(Result<Box<IrProfileDefinition>, String>),
    IrProfileDeleted {
        id: String,
        result: Result<(), String>,
    },
}

pub struct PresetWorker {
    requests: mpsc::Sender<Request>,
    updates: mpsc::Receiver<PresetUpdate>,
    thread: Option<thread::JoinHandle<()>>,
}

impl PresetWorker {
    pub fn spawn() -> Result<Self, std::io::Error> {
        let (request_tx, request_rx) = mpsc::channel();
        let (update_tx, update_rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("lowlab-presets".to_string())
            .spawn(move || worker_loop(request_rx, update_tx))?;
        let _ = request_tx.send(Request::LoadAll);
        let _ = request_tx.send(Request::LoadExportPresets);
        let _ = request_tx.send(Request::LoadIrProfiles);
        Ok(Self {
            requests: request_tx,
            updates: update_rx,
            thread: Some(thread),
        })
    }

    /// Reloads all user Creative Presets, Export Presets, and IR Profiles from
    /// disk off the UI thread.
    pub fn reload(&self) {
        let _ = self.requests.send(Request::LoadAll);
        let _ = self.requests.send(Request::LoadExportPresets);
        let _ = self.requests.send(Request::LoadIrProfiles);
    }

    pub fn save(&self, name: String, color: ColorGradingState, effects: EffectsState) {
        let _ = self.requests.send(Request::Save {
            name,
            color: Box::new(color),
            effects: Box::new(effects),
        });
    }

    pub fn delete(&self, id: String, path: PathBuf) {
        let _ = self.requests.send(Request::Delete { id, path });
    }

    pub fn save_export_preset(
        &self,
        name: String,
        values: ExportPresetValues,
        existing: Option<(String, PathBuf)>,
    ) {
        let _ = self.requests.send(Request::SaveExportPreset {
            name,
            values,
            existing,
        });
    }

    pub fn delete_export_preset(&self, id: String, path: PathBuf) {
        let _ = self
            .requests
            .send(Request::DeleteExportPreset { id, path });
    }

    pub fn save_ir_profile(&self, input: IrProfileSaveInput) {
        let _ = self.requests.send(Request::SaveIrProfile {
            input: Box::new(input),
        });
    }

    pub fn delete_ir_profile(&self, id: String, path: PathBuf) {
        let _ = self.requests.send(Request::DeleteIrProfile { id, path });
    }

    pub fn drain_updates(&self) -> Vec<PresetUpdate> {
        self.updates.try_iter().collect()
    }
}

impl Drop for PresetWorker {
    fn drop(&mut self) {
        let _ = self.requests.send(Request::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn worker_loop(requests: mpsc::Receiver<Request>, updates: mpsc::Sender<PresetUpdate>) {
    while let Ok(request) = requests.recv() {
        match request {
            Request::Shutdown => return,
            Request::LoadAll => {
                let mut all = presets::builtin_presets();
                let warning = match presets::user_presets_dir() {
                    Ok(dir) => {
                        let (user, warnings) = presets::load_user_presets_from(&dir);
                        all.extend(user);
                        (!warnings.is_empty()).then(|| warnings.join("; "))
                    }
                    Err(error) => Some(error.to_string()),
                };
                let _ = updates.send(PresetUpdate::Loaded {
                    presets: all,
                    warning,
                });
            }
            Request::Save {
                name,
                color,
                effects,
            } => {
                let result = presets::user_presets_dir()
                    .and_then(|dir| presets::save_user_preset_in(&dir, &name, *color, *effects))
                    .map(Box::new)
                    .map_err(|e| e.to_string());
                let _ = updates.send(PresetUpdate::Saved(result));
            }
            Request::Delete { id, path } => {
                let result = presets::delete_user_preset(&path).map_err(|e| e.to_string());
                let _ = updates.send(PresetUpdate::Deleted { id, result });
            }
            Request::LoadExportPresets => {
                let mut all = export_presets::builtin_export_presets();
                let warning = match export_presets::user_export_presets_dir() {
                    Ok(dir) => {
                        let (user, warnings) = export_presets::load_user_export_presets_from(&dir);
                        all.extend(user);
                        (!warnings.is_empty()).then(|| warnings.join("; "))
                    }
                    Err(error) => Some(error.to_string()),
                };
                let _ = updates.send(PresetUpdate::ExportPresetsLoaded {
                    presets: all,
                    warning,
                });
            }
            Request::SaveExportPreset {
                name,
                values,
                existing,
            } => {
                let result = export_presets::user_export_presets_dir()
                    .and_then(|dir| {
                        let existing_ref = existing
                            .as_ref()
                            .map(|(id, path)| (id.as_str(), path.as_path()));
                        export_presets::save_user_export_preset_in(&dir, &name, values, existing_ref)
                    })
                    .map(Box::new)
                    .map_err(|e| e.to_string());
                let _ = updates.send(PresetUpdate::ExportPresetSaved(result));
            }
            Request::DeleteExportPreset { id, path } => {
                let result =
                    export_presets::delete_user_export_preset(&path).map_err(|e| e.to_string());
                let _ = updates.send(PresetUpdate::ExportPresetDeleted { id, result });
            }
            Request::LoadIrProfiles => {
                let mut all = ir_profiles::builtin_ir_profiles();
                let warning = match ir_profiles::user_ir_profiles_dir() {
                    Ok(dir) => {
                        let (user, warnings) = ir_profiles::load_user_ir_profiles_from(&dir);
                        all.extend(user);
                        (!warnings.is_empty()).then(|| warnings.join("; "))
                    }
                    Err(error) => Some(error.to_string()),
                };
                let _ = updates.send(PresetUpdate::IrProfilesLoaded {
                    profiles: all,
                    warning,
                });
            }
            Request::SaveIrProfile { input } => {
                let result = ir_profiles::user_ir_profiles_dir()
                    .and_then(|dir| ir_profiles::save_user_ir_profile_in(&dir, *input))
                    .map(Box::new)
                    .map_err(|e| e.to_string());
                let _ = updates.send(PresetUpdate::IrProfileSaved(result));
            }
            Request::DeleteIrProfile { id, path } => {
                let result = ir_profiles::delete_user_ir_profile(&path).map_err(|e| e.to_string());
                let _ = updates.send(PresetUpdate::IrProfileDeleted { id, result });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn reload_emits_fresh_preset_snapshots() {
        let worker = PresetWorker::spawn().expect("spawn preset worker");
        let drain_cycle = |w: &PresetWorker| {
            let mut got_creative = false;
            let mut got_export = false;
            let mut got_ir = false;
            let deadline = Instant::now() + Duration::from_secs(5);
            while !(got_creative && got_export && got_ir) {
                for upd in w.drain_updates() {
                    match upd {
                        PresetUpdate::Loaded { .. } => got_creative = true,
                        PresetUpdate::ExportPresetsLoaded { .. } => got_export = true,
                        PresetUpdate::IrProfilesLoaded { .. } => got_ir = true,
                        _ => {}
                    }
                }
                assert!(Instant::now() < deadline, "preset worker cycle timed out");
                thread::sleep(Duration::from_millis(5));
            }
        };

        // Drain initial startup cycle, then trigger reload() and verify a second full cycle.
        drain_cycle(&worker);
        worker.reload();
        drain_cycle(&worker);
    }
}
