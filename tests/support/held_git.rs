// A git held up at a known point, for tests of what becomes of it when nobody
// waits for its answer any more.

/// Holds every git that reads a commit in one repository.
///
/// Git looks into `info/grafts` before the first commit it reads. A FIFO stands
/// there, so git stops at it, until the test lets go or ends it. The server's own
/// reads of a repository do not know that file.
pub struct HeldGit {
    grafts: std::path::PathBuf,
    /// Our end, once a git has the other.
    pipe: Option<tokio::net::unix::pipe::Sender>,
}

impl HeldGit {
    pub fn new(bare: &std::path::Path) -> Self {
        let grafts = bare.join("info/grafts");
        std::fs::create_dir_all(bare.join("info")).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(&grafts)
            .status()
            .expect("run mkfifo");
        assert!(made.success(), "mkfifo {}", grafts.display());
        Self { grafts, pipe: None }
    }

    /// Wait until a git is held.
    pub async fn is_reached(&mut self) {
        for _ in 0..3000 {
            // Refused for as long as nobody reads.
            let opened = tokio::net::unix::pipe::OpenOptions::new().open_sender(&self.grafts);
            if let Ok(pipe) = opened {
                self.pipe = Some(pipe);
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("no git came to read a commit");
    }

    /// Whether the git that was held has ended.
    pub fn has_ended(&self) -> bool {
        // A comment, should it live to read it.
        let said = self.pipe.as_ref().expect("a git is held").try_write(b"#\n");
        said.is_err_and(|error| error.kind() == std::io::ErrorKind::BrokenPipe)
    }

    /// Let it go on, and hold no other.
    pub fn release(mut self) {
        std::fs::remove_file(&self.grafts).unwrap();
        drop(self.pipe.take());
    }
}
