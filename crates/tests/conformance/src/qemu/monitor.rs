use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    time::Duration,
};

use anyhow::{Context, ensure};
use berth_types::{DeviceSlot, PciAddr};
use serde_json::{Value, json};

use crate::bench::Hardware;

/// A client of its own, for questions that the endpoint never asks.
pub struct Monitor {
    socket: BufReader<UnixStream>,
}

impl Monitor {
    pub fn attach(socket: UnixStream) -> anyhow::Result<Self> {
        socket.set_read_timeout(Some(Duration::from_secs(30)))?;
        let mut monitor = Self {
            socket: BufReader::new(socket),
        };
        monitor.ask("qmp_capabilities", Value::Null)?;
        Ok(monitor)
    }

    fn ask(&mut self, command: &str, arguments: Value) -> anyhow::Result<Value> {
        let mut request = json!({ "execute": command });
        if !arguments.is_null() {
            request["arguments"] = arguments;
        }
        writeln!(self.socket.get_ref(), "{request}")?;
        loop {
            let mut line = String::new();
            ensure!(self.socket.read_line(&mut line)? > 0, "QEMU hung up");
            let mut message: Value = serde_json::from_str(&line)?;
            if let Some(value) = message.get_mut("return") {
                return Ok(value.take());
            }
            ensure!(message.get("error").is_none(), "{command}: {message}");
        }
    }

    pub fn hardware(&mut self) -> anyhow::Result<Hardware> {
        let abi_of = |monitor: &mut Self, slot: &str, property: &str| {
            let path = format!("/machine/peripheral/{slot}");
            monitor.ask("qom-get", json!({ "path": path, "property": property }))
        };
        let machine = json!({ "path": "/machine", "property": "type" });
        let machine = text(&self.ask("qom-get", machine)?)?;
        let peripheral = json!({ "path": "/machine/peripheral" });
        let devices = self.ask("qom-list", peripheral)?;
        let names = devices.as_array().into_iter().flatten();
        let names: Vec<_> = names.filter_map(|device| device["name"].as_str()).collect();
        let mut hardware = Hardware {
            machine: machine.trim_end_matches("-machine").to_owned(),
            macs: BTreeMap::new(),
            disk_serials: BTreeMap::new(),
            smbios_uuid: Some(text(&self.ask("query-uuid", Value::Null)?["UUID"])?.parse()?),
            vmgenid: Some(
                text(&self.ask("query-vm-generation-id", Value::Null)?["guid"])?.parse()?,
            ),
            pci: BTreeMap::new(),
        };
        for name in names {
            let slot: DeviceSlot = name.parse()?;
            if name.starts_with("nic-") {
                let mac = text(&abi_of(self, name, "mac")?)?.parse()?;
                hardware.macs.insert(slot, mac);
            } else if name.starts_with("disk-") {
                let serial = text(&abi_of(self, name, "serial")?)?;
                hardware.disk_serials.insert(slot, serial);
            }
        }
        for bus in self
            .ask("query-pci", Value::Null)?
            .as_array()
            .context("no PCI buses")?
        {
            behind_ports(&bus["devices"], &mut hardware.pci)?;
        }
        Ok(hardware)
    }
}

fn text(value: &Value) -> anyhow::Result<String> {
    let text = value
        .as_str()
        .with_context(|| format!("{value} is not text"))?;
    Ok(text.to_owned())
}

/// The devices that sit behind a bridge, with the bus numbers that firmware gave them.
fn behind_ports(devices: &Value, found: &mut BTreeMap<DeviceSlot, PciAddr>) -> anyhow::Result<()> {
    for device in devices.as_array().into_iter().flatten() {
        let number = |name: &str| -> anyhow::Result<u8> {
            let number = device[name]
                .as_u64()
                .context("an address without a number")?;
            Ok(number.try_into()?)
        };
        let addr = PciAddr {
            bus: number("bus")?,
            device: number("slot")?,
            function: number("function")?,
        };
        if addr.bus != 0 {
            found.insert(text(&device["qdev_id"])?.parse()?, addr);
        }
        behind_ports(&device["pci_bridge"]["devices"], found)?;
    }
    Ok(())
}
