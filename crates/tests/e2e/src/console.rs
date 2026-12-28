use std::{
    io::{Read, Write},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use roost_checks::lifecycle;
use rustix::event::{PollFd, PollFlags, Timespec, poll};

pub struct Console {
    child: Child,
    pending: Vec<u8>,
}

impl Drop for Console {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Console {
    pub fn replay(mut cli: Command, name: &str, bytes: u32) -> Self {
        let child = cli
            .args(["vm", "console", name, "--replay", &bytes.to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("opening vm console");
        Self {
            child,
            pending: Vec::new(),
        }
    }

    pub fn handshake(&mut self, command: &str, reply: &str, until: Instant) -> bool {
        if self.line(command).is_err() {
            return false;
        }
        match self.observe(reply, until) {
            Some(true) => true,
            Some(false) => panic!("console handshake timed out"),
            None => false,
        }
    }

    pub fn failure(&mut self) -> Option<String> {
        let status = self.child.try_wait().expect("console status")?;
        let mut reason = Vec::new();
        self.child
            .stderr
            .take()
            .expect("console stderr")
            .read_to_end(&mut reason)
            .expect("console error");
        let text = String::from_utf8_lossy(&reason);
        assert!(!status.success(), "console ended unexpectedly: {text}");
        Some(text.into_owned())
    }

    pub fn queued_input(&mut self, nonce: &str, command: &str, resume: impl FnOnce()) {
        // Silence only proves the VM is paused once the new console has attached.
        self.expect(&format!("BEFORE-{nonce}"));
        self.write(command);
        lifecycle::queued_input(
            self,
            &format!("QUEUED-{nonce}"),
            Duration::from_secs(10),
            Self::heard,
            |_| {
                resume();
                Ok(())
            },
        )
        .expect("serial response across pause");
    }

    fn line(&mut self, command: &str) -> std::io::Result<()> {
        writeln!(
            self.child.stdin.as_mut().expect("console input"),
            "{command}"
        )
    }

    fn write(&mut self, command: &str) {
        self.line(command).expect("writing to console");
    }

    pub fn send(&mut self, command: &str, wanted: &str) {
        self.write(command);
        self.expect(wanted);
    }

    fn expect(&mut self, wanted: &str) {
        assert_eq!(
            self.observe(wanted, Instant::now() + Duration::from_secs(10)),
            Some(true),
            "console did not return {wanted}"
        );
    }

    fn heard(&mut self, marker: &str, interval: Duration) -> anyhow::Result<bool> {
        self.observe(marker, Instant::now() + interval)
            .ok_or_else(|| anyhow::anyhow!("console closed while waiting for {marker}"))
    }

    // An EOF during a quiet interval is a failure, even if no matching text arrived.
    fn observe(&mut self, marker: &str, until: Instant) -> Option<bool> {
        let pipe = self.child.stdout.as_mut().expect("console output");
        let mut chunk = [0; 4096];
        let mut from = 0;
        loop {
            if let Some(offset) = self.pending[from..]
                .windows(marker.len())
                .position(|s| s == marker.as_bytes())
            {
                self.pending.drain(..from + offset + marker.len());
                return Some(true);
            }
            let Some(left) = until.checked_duration_since(Instant::now()) else {
                return Some(false);
            };
            let timeout = Timespec::try_from(left).expect("poll duration");
            if poll(&mut [PollFd::new(pipe, PollFlags::IN)], Some(&timeout)).expect("poll console")
                == 0
            {
                return Some(false);
            }
            let count = pipe.read(&mut chunk).expect("read console");
            if count == 0 {
                return None;
            }
            from = (self.pending.len() + 1).saturating_sub(marker.len());
            self.pending.extend_from_slice(&chunk[..count]);
            assert!(
                self.pending.len() <= 1 << 20,
                "excessive guest console output"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_distinguishes_a_pause_from_eof_and_keeps_buffered_replies() {
        let child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut console = Console {
            child,
            pending: Vec::new(),
        };
        console.write("noise");
        assert_eq!(console.observe("missing", Instant::now()), Some(false));
        console.send("FIRST NEXT", "FIRST");
        console.expect("NEXT");
        console.write("EARLY");
        let queued = |console: &mut Console| {
            lifecycle::queued_input(
                console,
                "EARLY",
                Duration::from_secs(1),
                Console::heard,
                |_| panic!("resumed after a premature answer or console failure"),
            )
        };
        assert!(
            queued(&mut console)
                .unwrap_err()
                .to_string()
                .contains("paused")
        );
        assert!(!console.heard("missing", Duration::from_millis(10)).unwrap());
        drop(console.child.stdin.take());
        assert!(
            queued(&mut console)
                .unwrap_err()
                .to_string()
                .contains("closed")
        );
    }
}
