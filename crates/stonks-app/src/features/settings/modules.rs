//! Optional desktop modules. State outlives the settings overlay so it can be closed while work runs.
use crate::runtime::spawn_core;
use gpui_kit::*;
use stonks_core::shared_media::{self, Module, Status};

mod playback_log;
mod view;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operation {
    Install,
    Uninstall,
}

pub(in crate::features) struct Modules {
    status: Status,
    downloads: bool,
    pending: Option<(Module, Operation)>,
    failure: Option<(Module, String)>,
}

struct SharedModules(Entity<Modules>);
impl Global for SharedModules {}

impl Modules {
    fn shared(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<SharedModules>()
            .map(|state| state.0.clone())
    }

    pub(in crate::features) fn prepare(cx: &mut App) -> Entity<Self> {
        if let Some(modules) = Self::shared(cx) {
            return modules;
        }
        let modules = cx.new(|_| Self {
            status: shared_media::status(),
            downloads: shared_media::downloads_configured(),
            pending: None,
            failure: None,
        });
        cx.set_global(SharedModules(modules.clone()));
        modules
    }

    fn installed(&self, module: Module) -> bool {
        match module {
            Module::Playback => self.status.playback,
            Module::Youtube => self.status.youtube,
        }
    }

    fn failure_for(&self, module: Module) -> Option<&str> {
        self.failure
            .as_ref()
            .filter(|(failed, _)| *failed == module)
            .map(|(_, error)| error.as_str())
    }

    fn allows(&self, module: Module, operation: Operation) -> bool {
        if self.pending.is_some() {
            return false;
        }
        match operation {
            Operation::Install => {
                self.downloads
                    && !self.installed(module)
                    && (module != Module::Youtube || self.status.playback)
            }
            // A failed install can leave files without making that module usable.
            Operation::Uninstall => {
                (self.installed(module) || self.failure_for(module).is_some())
                    && (module != Module::Playback || !self.status.youtube)
            }
        }
    }

    fn apply(&mut self, module: Module, operation: Operation, cx: &mut Context<Self>) {
        if !self.allows(module, operation) {
            return;
        }
        self.pending = Some((module, operation));
        if self
            .failure
            .as_ref()
            .is_some_and(|(failed, _)| *failed == module)
        {
            self.failure = None;
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            let (status, result) = spawn_core(async move {
                let result = match operation {
                    Operation::Install => shared_media::install(module).await,
                    Operation::Uninstall => shared_media::uninstall(module).await,
                };
                (shared_media::status(), result)
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                this.status = status;
                this.pending = None;
                if let Err(error) = result {
                    this.failure = Some((module, error));
                }
                cx.notify();
            });
        })
        .detach();
    }
}

pub(in crate::features) fn playback_available(cx: &App) -> bool {
    Modules::shared(cx).map_or_else(
        || shared_media::status().playback,
        |state| state.read(cx).status.playback,
    )
}

pub(super) fn render(cx: &App) -> Div {
    div().children(Modules::shared(cx).map(view::Trigger))
}

#[cfg(test)]
mod tests {
    use super::{Module, Modules, Operation, Status};

    fn modules_without_downloads() -> Modules {
        Modules {
            status: Status {
                playback: false,
                youtube: false,
            },
            downloads: false,
            pending: None,
            failure: None,
        }
    }

    #[test]
    fn operations_respect_download_configuration_dependencies_and_pending_work() {
        use Module::{Playback, Youtube};
        use Operation::{Install, Uninstall};
        let mut modules = modules_without_downloads();
        assert!(!modules.allows(Playback, Install));
        assert!(!modules.allows(Playback, Uninstall));
        modules.downloads = true;
        assert!(modules.allows(Playback, Install));
        assert!(!modules.allows(Youtube, Install));
        modules.status.playback = true;
        assert!(modules.allows(Youtube, Install));
        modules.pending = Some((Youtube, Install));
        assert!(!modules.allows(Playback, Uninstall));
        assert!(!modules.allows(Youtube, Install));
        modules.pending = None;
        modules.status.youtube = true;
        modules.downloads = false;
        assert!(!modules.allows(Playback, Uninstall));
        assert!(modules.allows(Youtube, Uninstall));
        modules.status.youtube = false;
        assert!(modules.allows(Playback, Uninstall));
        assert!(!modules.allows(Youtube, Uninstall));
        modules.status.playback = false;
        modules.failure = Some((Youtube, "unusable YouTube files".into()));
        assert!(modules.allows(Youtube, Uninstall));
        assert!(!modules.allows(Playback, Uninstall));
    }
}
