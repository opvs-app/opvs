use anyhow::Result;
use tracing::info;

use crate::bus::{EventBus, OpvsEvent};

#[derive(Debug, Clone)]
pub struct ModuleMeta {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
}

pub trait OpvsModule: Send + Sync {
    fn meta(&self) -> ModuleMeta;
    fn start(&mut self, bus: &EventBus) -> Result<()>;
    fn stop(&mut self) -> Result<()>;
    fn is_running(&self) -> bool;
}

struct ModuleEntry {
    module: Box<dyn OpvsModule>,
    enabled: bool,
}

#[derive(Default)]
pub struct ModuleManager {
    entries: Vec<ModuleEntry>,
}

impl ModuleManager {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub fn register(
        &mut self,
        mut module: Box<dyn OpvsModule>,
        enabled: bool,
        bus: &EventBus,
    ) -> Result<()> {
        let meta = module.meta();
        if enabled {
            module.start(bus)?;
            info!(module = meta.id, "Модуль запущен при старте");
        } else {
            info!(
                module = meta.id,
                "Модуль зарегистрирован в выключенном состоянии"
            );
        }
        self.entries.push(ModuleEntry { module, enabled });
        Ok(())
    }

    pub fn is_enabled(&self, id: &str) -> Option<bool> {
        self.entries
            .iter()
            .find(|e| e.module.meta().id == id)
            .map(|e| e.enabled)
    }

    pub fn set_enabled(&mut self, id: &str, enabled: bool, bus: &EventBus) -> Result<bool> {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.module.meta().id == id) {
            if entry.enabled == enabled {
                return Ok(enabled);
            }
            if enabled {
                entry.module.start(bus)?;
            } else {
                entry.module.stop()?;
            }
            entry.enabled = enabled;
            bus.publish(OpvsEvent::ModuleToggled {
                id: id.to_string(),
                enabled,
            });
            return Ok(enabled);
        }
        anyhow::bail!("Модуль '{id}' не найден");
    }

    pub fn list(&self) -> Vec<(ModuleMeta, bool)> {
        self.entries
            .iter()
            .map(|e| (e.module.meta(), e.enabled))
            .collect()
    }
}
