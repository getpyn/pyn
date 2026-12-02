//! Answers that need the disk (does this folder exist? what project is in it? which folder did the user pick?),
//! worked out on a background thread. A network path can block for many seconds, which would freeze the whole
//! window if it were checked while drawing a frame.

use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

/// Typing has to pause this long before the input is checked, so a path is not probed on every keystroke.
const DEBOUNCE: Duration = Duration::from_millis(350);

/// The answer to `run(input)` for the latest input, computed off the UI thread. At most one probe runs at a time;
/// an answer for an input that has since changed is kept only until the new input is checked.
pub struct Probe<T> {
    run: fn(&str) -> T,
    changed: Option<(String, Instant)>,
    in_flight: Option<(String, Receiver<T>)>,
    answer: Option<(String, T)>,
}

impl<T: Clone + Send + 'static> Probe<T> {
    pub fn new(run: fn(&str) -> T) -> Self {
        Self { run, changed: None, in_flight: None, answer: None }
    }

    /// The answer for `input`, or `None` while it is still being worked out (the window is repainted when it is).
    pub fn get(&mut self, input: &str, ctx: &egui::Context) -> Option<T> {
        self.collect();
        if let Some((key, value)) = &self.answer {
            if key == input {
                return Some(value.clone());
            }
        }
        if self.changed.as_ref().map(|(key, _)| key.as_str()) != Some(input) {
            self.changed = Some((input.to_string(), Instant::now()));
        }
        let settled = self.changed.as_ref().is_some_and(|(_, at)| at.elapsed() >= DEBOUNCE);
        if settled && self.in_flight.is_none() {
            self.spawn(input, ctx);
        } else if !settled {
            ctx.request_repaint_after(DEBOUNCE);
        }
        None
    }

    /// Checks `input` right away (no debounce), for an explicit action such as choosing a folder.
    pub fn start_now(&mut self, input: &str, ctx: &egui::Context) {
        self.collect();
        let past = Instant::now().checked_sub(DEBOUNCE).unwrap_or_else(Instant::now);
        self.changed = Some((input.to_string(), past));
        if self.in_flight.is_none() {
            self.spawn(input, ctx);
        }
    }

    fn collect(&mut self) {
        let Some((key, receiver)) = &self.in_flight else { return };
        match receiver.try_recv() {
            Ok(value) => {
                self.answer = Some((key.clone(), value));
                self.in_flight = None;
            }
            Err(TryRecvError::Empty) => {}
            // The probe thread panicked: forget it so the input can be checked again.
            Err(TryRecvError::Disconnected) => self.in_flight = None,
        }
    }

    fn spawn(&mut self, input: &str, ctx: &egui::Context) {
        let (sender, receiver) = mpsc::channel();
        let (run, key, ctx) = (self.run, input.to_string(), ctx.clone());
        std::thread::spawn(move || {
            let _ = sender.send(run(&key));
            ctx.request_repaint();
        });
        self.in_flight = Some((input.to_string(), receiver));
    }
}

/// A native folder picker on its own thread: the dialog is modal and would otherwise stop the window from
/// repainting (and every probe above from reporting) until it closes.
pub struct FolderPicker {
    pending: Option<Receiver<Option<std::path::PathBuf>>>,
}

impl FolderPicker {
    pub fn new() -> Self {
        Self { pending: None }
    }

    pub fn is_open(&self) -> bool {
        self.pending.is_some()
    }

    /// Opens the dialog unless one is already open. `start_in` is only used if it is an existing folder, which is
    /// checked on the picker thread.
    pub fn open(&mut self, title: &'static str, start_in: String, ctx: &egui::Context) {
        if self.pending.is_some() {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let mut dialog = rfd::FileDialog::new().set_title(title);
            if !start_in.trim().is_empty() && std::path::Path::new(start_in.trim()).is_dir() {
                dialog = dialog.set_directory(start_in.trim());
            }
            let _ = sender.send(dialog.pick_folder());
            ctx.request_repaint();
        });
        self.pending = Some(receiver);
    }

    /// The chosen folder once the dialog has closed with a choice.
    pub fn take(&mut self) -> Option<std::path::PathBuf> {
        let receiver = self.pending.as_ref()?;
        match receiver.try_recv() {
            Ok(choice) => {
                self.pending = None;
                choice
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.pending = None;
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait_for<T: Clone + Send + 'static>(probe: &mut Probe<T>, input: &str, ctx: &egui::Context) -> T {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(value) = probe.get(input, ctx) {
                return value;
            }
            assert!(Instant::now() < deadline, "probe did not answer");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn answers_only_for_the_current_input() {
        let ctx = egui::Context::default();
        let mut probe = Probe::new(|s: &str| s.len());
        assert_eq!(probe.get("abc", &ctx), None, "nothing until the input settles");
        assert_eq!(wait_for(&mut probe, "abc", &ctx), 3);
        assert_eq!(probe.get("abcdef", &ctx), None, "an answer for older input is not reused");
        assert_eq!(wait_for(&mut probe, "abcdef", &ctx), 6);
    }

    #[test]
    fn start_now_skips_the_debounce() {
        let ctx = egui::Context::default();
        let mut probe = Probe::new(|s: &str| s.to_uppercase());
        probe.start_now("x", &ctx);
        assert!(probe.in_flight.is_some(), "started without waiting for the debounce");
        assert_eq!(wait_for(&mut probe, "x", &ctx), "X");
    }
}
