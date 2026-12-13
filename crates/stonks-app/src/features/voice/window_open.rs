use gpui_kit::{AnyWindowHandle, App, AsyncApp, Entity, Render, Task, Window, WindowOptions};
use std::{cell::Cell, rc::Rc};

pub(super) struct PendingWindow {
    task: Task<()>,
    state: Rc<Cell<OpenState>>,
}

#[derive(Clone, Copy)]
enum OpenState {
    Waiting,
    Built(AnyWindowHandle),
    Cancelled,
    Completed,
}

fn record_build(state: &Cell<OpenState>, handle: AnyWindowHandle) -> bool {
    match state.get() {
        OpenState::Waiting => {
            state.set(OpenState::Built(handle));
            true
        }
        OpenState::Cancelled => false,
        OpenState::Built(_) | OpenState::Completed => unreachable!("one build per request"),
    }
}

impl PendingWindow {
    /// `complete` returns whether the caller took ownership of the opened window.
    pub(super) fn open<V: Render>(
        options: WindowOptions,
        cx: &mut App,
        build: impl FnOnce(&mut Window, &mut App) -> Entity<V> + 'static,
        complete: impl FnOnce(gpui_kit::Result<(AnyWindowHandle, Entity<V>)>, &mut App) -> bool
            + 'static,
    ) -> Self {
        let state = Rc::new(Cell::new(OpenState::Waiting));
        let task = cx.spawn({
            let state = state.clone();
            async move |cx: &mut AsyncApp| {
                let opening = cx.update(|cx| {
                    let state = state.clone();
                    gpui_kit::open_window(options, cx, move |window, cx| {
                        // The native open can run before cancellation reaches Kit's inner task.
                        if !record_build(&state, window.window_handle()) {
                            window.defer(cx, |window, _| window.remove_window());
                        }
                        build(window, cx)
                    })
                });
                let result = opening.await;
                cx.update(|cx| {
                    let built = state.replace(OpenState::Completed);
                    if !matches!(built, OpenState::Cancelled) && !complete(result, cx) {
                        if let OpenState::Built(handle) = built {
                            close_window(handle, cx);
                        }
                    }
                });
            }
        });
        Self { task, state }
    }

    pub(super) fn cancel(self, close: impl FnOnce(AnyWindowHandle)) {
        let built = self.state.replace(OpenState::Cancelled);
        drop(self.task);
        // The native window may already exist even though Kit has not returned it.
        if let OpenState::Built(handle) = built {
            close(handle);
        }
    }
}

pub(super) fn close_window(handle: AnyWindowHandle, cx: &mut App) {
    if handle
        .update(cx, |_, window, _| window.remove_window())
        .is_err()
    {
        // GPUI temporarily takes a window out of its registry while updating it.
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{record_build, OpenState, PendingWindow};
    use gpui_kit::{AnyWindowHandle, Empty, Task, WindowHandle, WindowId};
    use std::{cell::Cell, rc::Rc};

    fn pending() -> PendingWindow {
        PendingWindow {
            task: Task::ready(()),
            state: Rc::new(Cell::new(OpenState::Waiting)),
        }
    }

    fn fake_handle() -> AnyWindowHandle {
        WindowHandle::<Empty>::new(WindowId::from(1)).into()
    }

    #[test]
    fn cancel_before_build_rejects_a_late_builder() {
        let request = pending();
        let state = request.state.clone();
        request.cancel(|_| panic!("no window was built"));
        assert!(!record_build(&state, fake_handle()));
    }

    #[test]
    fn cancel_between_build_and_completion_closes_the_built_window() {
        let request = pending();
        let state = request.state.clone();
        let handle = fake_handle();
        assert!(record_build(&state, handle));
        let closed = Cell::new(None);
        request.cancel(|handle| closed.set(Some(handle)));
        assert_eq!(closed.get(), Some(handle));
        assert!(matches!(state.get(), OpenState::Cancelled));
    }
}
