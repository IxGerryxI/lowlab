//! Background worker for user preset TOML I/O (`$XDG_CONFIG_HOME/lowlab/presets/`).
//!
//! Keeps disk scanning, atomic saves, and file deletion strictly off the egui
//! UI thread (AGENTS.md Concurrency & State).

use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;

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
        Ok(Self {
            requests: request_tx,
            updates: update_rx,
            thread: Some(thread),
        })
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
        }
    }
}
