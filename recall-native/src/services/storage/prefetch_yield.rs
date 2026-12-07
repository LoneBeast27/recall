//! The smart-cache editor step, cut short for on-demand work on the drive.
use super::PrepareEditor;

/// Runs `prepare` on `path` and says whether `stop` ever answered true while it ran, so an
/// error caused by the stop can be told from a real failure.
pub(super) fn prepare_yielding(prepare: PrepareEditor, path: &str, stop: &dyn Fn() -> bool) -> (Result<u64, String>, bool) {
    let stopped = std::cell::Cell::new(false);
    let watched = || {
        let now = stop();
        if now {
            stopped.set(true);
        }
        now
    };
    let result = prepare(path, &watched);
    (result, stopped.get())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn waits_for_stop(_: &str, stop: &dyn Fn() -> bool) -> Result<u64, String> {
        while !stop() {}
        Err("prepare media: no longer needed".into())
    }

    fn finishes(_: &str, _: &dyn Fn() -> bool) -> Result<u64, String> {
        Ok(42)
    }

    fn fails(_: &str, stop: &dyn Fn() -> bool) -> Result<u64, String> {
        let _ = stop();
        Err("prepare media: bad clip".into())
    }

    #[test]
    fn a_prep_cut_off_for_demand_reports_the_stop() {
        let polls = Cell::new(0);
        let stop = || {
            polls.set(polls.get() + 1);
            polls.get() >= 3
        };
        let (result, stopped) = prepare_yielding(waits_for_stop, "clip.mp4", &stop);
        assert!(result.is_err());
        assert!(stopped, "the stop answered true, so the item goes back to the front");
    }

    #[test]
    fn a_finished_prep_is_not_a_stop() {
        assert_eq!(prepare_yielding(finishes, "clip.mp4", &|| false), (Ok(42), false));
    }

    #[test]
    fn a_failed_prep_without_a_stop_is_a_real_failure() {
        let (result, stopped) = prepare_yielding(fails, "clip.mp4", &|| false);
        assert_eq!(result, Err("prepare media: bad clip".to_string()));
        assert!(!stopped);
    }
}
