//! What a job has printed so far.
//!
//! A job that is stopped — its time is up, or a step's — is stopped by dropping
//! the future that runs it, and whatever that future holds is gone with it. So
//! what the job prints is kept here, outside of it, and whoever stops the job
//! still has the log up to that moment.
//!
//! It is kept the way it is captured ([`CapturedStream`]): the beginning and the
//! end of each stream within the job's limits, however much is printed.

use std::sync::{Arc, Mutex, MutexGuard};

use crate::ci_steps::{cap_log, push_line};
use crate::job_masks::{mask_log, JobMasks, OrderReader};
use crate::live_log::Stream;
use crate::log_cut::Uncut;
use crate::log_mask::LogMask;
use crate::CapturedStream;

/// A handle on what one job has printed. A clone is the same one.
#[derive(Clone, Default)]
pub struct Printed(Arc<Mutex<Parts>>);

#[derive(Default)]
struct Parts {
    /// What the runner has to say ahead of the steps. Masked.
    before: String,
    /// The log of the steps that have ended, with their headings. Masked.
    steps: String,
    /// Which step runs now, and its heading.
    step: Option<(usize, String)>,
    /// What is masked in the output of the steps.
    masks: JobMasks,
    /// What reads the orders to mask something out of each stream.
    orders: [OrderReader; 2],
    /// What the process that runs now, or the last one, has printed.
    stdout: CapturedStream,
    stderr: CapturedStream,
}

/// A step that a job was stopped in.
pub struct OpenStep {
    pub number: usize,
    /// What it has printed.
    pub log: String,
}

impl Printed {
    fn parts(&self) -> MutexGuard<'_, Parts> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A process starts, and `limit` bytes of each of its streams are kept.
    pub(crate) fn process_begins(&self, limit: usize) {
        let mut parts = self.parts();
        parts.end_of_output();
        parts.stdout = CapturedStream::new(limit);
        parts.stderr = CapturedStream::new(limit);
    }

    pub(crate) fn push(&self, stream: Stream, bytes: &[u8]) {
        let parts = &mut *self.parts();
        let [of_stdout, of_stderr] = &mut parts.orders;
        let (kept, orders) = match stream {
            Stream::Stdout => (&mut parts.stdout, of_stdout),
            Stream::Stderr => (&mut parts.stderr, of_stderr),
        };
        let whole = !kept.truncated();
        kept.push(bytes);
        if whole && kept.truncated() {
            parts.masks.prepare_a_cut();
        }
        // The script of a job without steps gives no orders.
        if parts.step.is_some() {
            orders.push(bytes, &mut parts.masks);
        }
    }

    /// The process prints nothing more: both of its streams, and what no cut in
    /// them may go through.
    pub(crate) fn process_ended(&self) -> (CapturedStream, CapturedStream, Uncut) {
        let mut parts = self.parts();
        parts.end_of_output();
        let uncut = parts.masks.uncut();
        (parts.stdout.clone(), parts.stderr.clone(), uncut)
    }

    /// A job without steps begins. Its output is masked by who asks for it, and no
    /// cut in it goes through anything of `uncut`.
    pub(crate) fn job_begins(&self, uncut: Uncut) {
        self.steps_begin(LogMask::new(&[]), uncut);
    }

    /// The steps begin, and `own` is what is masked in all they print. No cut in
    /// that goes through anything of `uncut`, or of what they ask to be masked.
    pub(crate) fn steps_begin(&self, own: LogMask, uncut: Uncut) {
        self.parts().masks = JobMasks::of(own, uncut);
    }

    /// What no cut in the job's log may go through.
    pub(crate) fn uncut(&self) -> Uncut {
        self.parts().masks.uncut()
    }

    /// What everything printed until now is masked with, to its last byte; `None`
    /// when the steps asked for more than is masked, and nothing may be shown.
    pub(crate) fn mask(&self) -> Option<LogMask> {
        let mut parts = self.parts();
        parts.end_of_output();
        parts.masks.mask()
    }

    /// What the steps asked to be masked beside the first `known` values, by what
    /// has been read; `None` as with [`Self::mask`].
    pub(crate) fn masks_after(&self, known: usize) -> Option<Vec<String>> {
        let parts = self.parts();
        (!parts.masks.too_much()).then(|| parts.masks.after(known).to_vec())
    }

    /// What the process has printed, as its log shows it: not masked.
    pub(crate) fn of_the_process(&self) -> String {
        self.parts().of_the_process()
    }

    /// Something of the runner's own, ahead of the steps.
    pub(crate) fn before_the_steps(&self, text: &str) {
        self.parts().before = text.to_owned();
    }

    pub(crate) fn step_begins(&self, number: usize, heading: String) {
        let mut parts = self.parts();
        parts.end_of_output();
        parts.step = Some((number, heading));
        parts.stdout = CapturedStream::default();
        parts.stderr = CapturedStream::default();
    }

    /// The step has ended: `log` is that of every step that has.
    pub(crate) fn step_ended(&self, log: String) {
        let mut parts = self.parts();
        parts.end_of_output();
        parts.steps = log;
        parts.step = None;
        parts.stdout = CapturedStream::default();
        parts.stderr = CapturedStream::default();
    }

    /// The step that runs now, if one does.
    pub fn open_step(&self) -> Option<OpenStep> {
        let mut parts = self.parts();
        let number = parts.step.as_ref()?.0;
        Some(OpenStep {
            number,
            log: parts.of_the_step(),
        })
    }

    /// The log of a job that was stopped now, with `why` on a line of its own at
    /// its end. The job's secrets are masked in what its steps have printed, and
    /// still to be masked in the output of a job without steps.
    pub fn log_of_stopped(&self, why: &str) -> String {
        let mut parts = self.parts();
        let of_the_step = parts.of_the_step();
        let mut log = parts.before.clone();
        if !log.is_empty() && !log.ends_with('\n') {
            log.push('\n');
        }
        if let Some((_, heading)) = &parts.step {
            let mut steps = parts.steps.clone();
            push_line(&mut steps, &format!("{heading} — cancelled"));
            steps.push_str(&of_the_step);
            let uncut = parts.masks.uncut();
            log.push_str(&cap_log(steps, crate::MAX_JOB_LOG_BYTES, &uncut));
        } else {
            log.push_str(&parts.steps);
            log.push_str(&of_the_step);
        }
        push_line(&mut log, why);
        log
    }
}

impl Parts {
    /// Nothing follows what was printed: a last line without an end is whole.
    fn end_of_output(&mut self) {
        for orders in &mut self.orders {
            orders.finish(&mut self.masks);
        }
    }

    /// What the process that has ended, or is stopped now, has printed.
    fn of_the_process(&mut self) -> String {
        // First: what the last line asks to be masked is not cut either.
        self.end_of_output();
        crate::log_of(&self.stdout, &self.stderr, &self.masks.uncut())
    }

    fn of_the_step(&mut self) -> String {
        let log = self.of_the_process();
        if self.step.is_none() {
            return log;
        }
        mask_log(self.masks.mask().as_ref(), &log)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// card_a911d0721408: with many values the table that says where a log may be
    /// cut takes megabytes, and most logs are never cut.
    #[test]
    fn the_table_for_a_cut_is_made_once_there_is_one() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        // What was given to the only thread for such work before this is done.
        let work_is_done = || runtime.block_on(async { tokio::task::spawn_blocking(|| ()).await });
        let _inside = runtime.enter();
        let secret = "a long secret ".repeat(2000);
        let uncut = Uncut::of_secrets(std::slice::from_ref(&secret));
        let printed = Printed::default();
        printed.job_begins(uncut.clone());

        printed.process_begins(100);
        printed.push(Stream::Stdout, &[b'.'; 100]);
        let (stdout, stderr, of_the_job) = printed.process_ended();
        assert_eq!(crate::log_of(&stdout, &stderr, &of_the_job).len(), 100);
        cap_log("short".to_owned(), 100, &of_the_job);
        work_is_done().unwrap();
        assert!(!uncut.has_table(), "nothing was cut");

        printed.process_begins(100);
        printed.push(Stream::Stderr, secret.as_bytes());
        work_is_done().unwrap();
        assert!(uncut.has_table(), "the cut would wait for it");
        let shown = printed.of_the_process();
        assert!(shown.contains("bytes of stderr omitted here"), "{shown}");
        assert!(!shown.contains("secret"), "{shown}");
    }
}
