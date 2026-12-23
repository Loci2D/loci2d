use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(10);

type OutputReader = (Receiver<io::Result<Vec<u8>>>, JoinHandle<()>);

pub struct ServerProcess {
    child: Child,
    stdout: Option<OutputReader>,
    stderr: Option<OutputReader>,
}

impl ServerProcess {
    pub fn spawn(command: &mut Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start server subprocess");
        let stdout = Some(Self::drain(child.stdout.take().unwrap()));
        let stderr = Some(Self::drain(child.stderr.take().unwrap()));
        Self {
            child,
            stdout,
            stderr,
        }
    }

    fn drain(mut pipe: impl Read + Send + 'static) -> OutputReader {
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let mut bytes = Vec::new();
            let result = pipe.read_to_end(&mut bytes).map(|_| bytes);
            let _ = tx.send(result);
        });
        (rx, handle)
    }

    pub fn stdin(&mut self) -> &mut ChildStdin {
        self.child.stdin.as_mut().expect("server stdin")
    }

    pub fn await_condition<T>(&mut self, stage: &str, mut check: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + DEADLINE;
        loop {
            assert!(
                self.child.try_wait().unwrap().is_none(),
                "[{stage}] child exited early"
            );
            if let Some(value) = check() {
                return value;
            }
            assert!(Instant::now() < deadline, "[{stage}] observation timed out");
            thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn fifo_writer(&mut self, fifo: &Path, stage: &str) -> File {
        // O_NONBLOCK differs between Linux and the BSD-derived Unix targets.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        const O_NONBLOCK: i32 = 0o4000;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        const O_NONBLOCK: i32 = 0x0004;
        const ENXIO: i32 = 6;
        self.await_condition(stage, || {
            match OpenOptions::new()
                .write(true)
                .custom_flags(O_NONBLOCK)
                .open(fifo)
            {
                Ok(file) => Some(file),
                Err(error) if error.raw_os_error() == Some(ENXIO) => None,
                Err(error) => panic!("[{stage}] FIFO writer failed: {error}"),
            }
        })
    }

    pub fn sigint(&mut self) {
        assert!(
            self.child.try_wait().unwrap().is_none(),
            "child exited before SIGINT"
        );
        let status = Command::new("kill")
            .args(["-s", "INT", &self.child.id().to_string()])
            .status()
            .expect("send SIGINT");
        assert!(status.success(), "SIGINT dispatch failed");
    }

    fn collect(reader: &mut Option<OutputReader>) -> String {
        let (rx, _) = reader.as_ref().unwrap();
        let bytes = rx
            .recv_timeout(DEADLINE)
            .expect("wait for output drain")
            .expect("read child output");
        let (_, handle) = reader.take().unwrap();
        handle.join().unwrap();
        String::from_utf8(bytes).expect("UTF-8 server output")
    }

    pub fn finish(mut self) -> (ExitStatus, String, String) {
        let deadline = Instant::now() + DEADLINE;
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "server subprocess did not exit");
            thread::sleep(Duration::from_millis(5));
        };
        (
            status,
            Self::collect(&mut self.stdout),
            Self::collect(&mut self.stderr),
        )
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for (rx, handle) in self.stdout.take().into_iter().chain(self.stderr.take()) {
            if rx.recv_timeout(DEADLINE).is_ok() || handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
}
