#[derive(Clone, Copy)]
pub(super) enum MainWindow<H> {
    Closed,
    Opening { hide_requested: bool },
    Open(H),
}

impl<H: Copy> MainWindow<H> {
    pub(super) fn begin_open(&mut self) -> bool {
        if matches!(self, Self::Closed) {
            *self = Self::Opening {
                hide_requested: false,
            };
            true
        } else {
            false
        }
    }

    pub(super) fn request_visibility(&mut self, visible: bool) {
        if let Self::Opening { hide_requested } = self {
            *hide_requested = !visible;
        }
    }

    pub(super) fn finish_open(&mut self, handle: H) -> bool {
        let hide_requested = matches!(
            *self,
            Self::Opening {
                hide_requested: true
            }
        );
        *self = Self::Open(handle);
        hide_requested
    }

    pub(super) fn handle(self) -> Option<H> {
        match self {
            Self::Open(handle) => Some(handle),
            _ => None,
        }
    }

    pub(super) fn close(&mut self, is_closed: impl FnOnce(H) -> bool) -> bool {
        if !self.handle().is_some_and(is_closed) {
            return false;
        }
        *self = Self::Closed;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::MainWindow;

    #[test]
    fn startup_coalesces_until_a_handle_is_available() {
        let mut window = MainWindow::Closed;
        assert!(window.begin_open());
        assert!(!window.begin_open());
        assert_eq!(window.handle(), None);

        assert!(!window.finish_open(1));
        assert!(!window.begin_open());
        assert_eq!(window.handle(), Some(1));
        assert!(window.close(|id| id == 1));
        assert!(matches!(window, MainWindow::Closed));
    }

    #[test]
    fn latest_visibility_request_applies_when_startup_finishes() {
        let mut window = MainWindow::Closed;
        assert!(window.begin_open());
        window.request_visibility(false);
        assert!(window.finish_open(1));
        assert!(window.close(|id| id == 1));

        assert!(window.begin_open());
        window.request_visibility(false);
        window.request_visibility(true);
        assert!(!window.finish_open(2));
    }

    #[test]
    fn unrelated_closes_do_not_clear_the_main_window() {
        let mut window = MainWindow::Closed;
        assert!(window.begin_open());
        assert!(!window.close(|id| id == 1));
        assert!(matches!(window, MainWindow::Opening { .. }));

        window = MainWindow::Open(2);
        assert!(!window.close(|id| id == 1));
        assert_eq!(window.handle(), Some(2));
        assert!(window.close(|id| id == 2));
        assert!(matches!(window, MainWindow::Closed));
    }
}
