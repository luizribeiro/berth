//! A QEMU without a guest. It reads the disks that are in its own format, as it does for a VM, so
//! nothing else has to understand files that a VMM has written.

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

use anyhow::{Context, bail};
use serde_json::{Value, json};

use crate::{
    Site,
    disk::{Content, Disk, DiskFiles, Format},
    nbd::Client,
};

const SOCKET: &str = "nbd.sock";

pub struct Qemu {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    socket: PathBuf,
}

impl Drop for Qemu {
    fn drop(&mut self) {
        // It only reads, so nothing is lost.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn node(number: usize) -> String {
    format!("disk-{number}")
}

fn format_name(format: Format) -> &'static str {
    match format {
        Format::Raw => "raw",
        Format::Qcow2 => "qcow2",
    }
}

fn arguments(site: &Site) -> Vec<String> {
    let mut arguments: Vec<_> = [
        "-machine",
        "none",
        "-no-user-config",
        "-nodefaults",
        "-display",
        "none",
        "-S",
        "-sandbox",
        "on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny",
        "-qmp",
        "stdio",
    ]
    .map(str::to_owned)
    .into();
    for (number, disk) in site.disks.iter().enumerate() {
        let DiskFiles::Overlay {
            top,
            base,
            base_format,
        } = disk
        else {
            continue;
        };
        for file in [top, base] {
            arguments.extend(["-add-fd".to_owned(), format!("fd={file},set={file}")]);
        }
        let file = |file| {
            json!({
                "driver": "file",
                "filename": format!("/dev/fdset/{file}"),
                "read-only": true,
            })
        };
        let node = json!({
            "node-name": node(number),
            "driver": "qcow2",
            "read-only": true,
            "file": file(top),
            // Not what the file says about it, which the VMM could have changed.
            "backing": {
                "driver": format_name(*base_format),
                "read-only": true,
                "file": file(base),
            },
        });
        arguments.extend(["-blockdev".to_owned(), node.to_string()]);
    }
    arguments
}

impl Qemu {
    pub fn start(site: &Site) -> anyhow::Result<Self> {
        let socket = site.directory.join(SOCKET);
        match std::fs::remove_file(&socket) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error).context("removing an old socket");
            }
            _ => {}
        }
        let mut child = Command::new(&site.qemu)
            .args(arguments(site))
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("starting QEMU")?;
        let input = child.stdin.take().context("QEMU has no input")?;
        let output = child.stdout.take().context("QEMU has no output")?;
        let mut qemu = Self {
            child,
            input,
            output: BufReader::new(output),
            socket,
        };
        // Its greeting.
        qemu.line().context("starting QEMU")?;
        qemu.execute("qmp_capabilities", &json!({}))?;
        let path = qemu
            .socket
            .to_str()
            .context("the socket has no plain name")?;
        let address = json!({ "addr": { "type": "unix", "data": { "path": path } } });
        qemu.execute("nbd-server-start", &address)?;
        for (number, disk) in site.disks.iter().enumerate() {
            if let DiskFiles::Overlay { .. } = disk {
                let node = node(number);
                let export = json!({
                    "type": "nbd",
                    "id": node,
                    "node-name": node,
                    "name": node,
                    "writable": false,
                });
                qemu.execute("block-export-add", &export)?;
            }
        }
        Ok(qemu)
    }

    fn line(&mut self) -> anyhow::Result<Value> {
        let mut line = String::new();
        if self.output.read_line(&mut line)? == 0 {
            let status = self.child.wait()?;
            bail!("QEMU ended: {status}");
        }
        serde_json::from_str(&line).context("reading an answer of QEMU")
    }

    fn execute(&mut self, command: &str, arguments: &Value) -> anyhow::Result<()> {
        let request = json!({ "execute": command, "arguments": arguments });
        writeln!(self.input, "{request}").context("speaking to QEMU")?;
        loop {
            let answer = self.line()?;
            if answer.get("return").is_some() {
                return Ok(());
            }
            if let Some(error) = answer.get("error") {
                bail!("QEMU refuses {command}: {}", error["desc"]);
            }
        }
    }

    pub fn disk(&self, number: usize) -> anyhow::Result<QemuDisk> {
        let mut disk = QemuDisk {
            socket: self.socket.clone(),
            export: node(number),
            size: 0,
        };
        disk.size = disk.connect()?.size();
        Ok(disk)
    }
}

pub struct QemuDisk {
    socket: PathBuf,
    export: String,
    size: u64,
}

impl QemuDisk {
    fn connect(&self) -> anyhow::Result<Client<UnixStream>> {
        let stream = UnixStream::connect(&self.socket).context("connecting to QEMU")?;
        Client::new(stream, &self.export).context("opening the disk")
    }
}

impl Disk for QemuDisk {
    fn size(&self) -> u64 {
        self.size
    }

    fn open(&self) -> anyhow::Result<Box<dyn Content>> {
        Ok(Box::new(self.connect()?))
    }
}
