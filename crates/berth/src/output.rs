use berth_api::Vm;
use clap::ValueEnum;
use serde::Serialize;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum Format {
    #[default]
    Table,
    /// The object as the API returns it.
    Json,
}

pub fn json(value: &impl Serialize) -> anyhow::Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

pub fn vms(vms: &[Vm]) {
    let mut rows =
        vec![["NAME", "PROJECT", "PHASE", "NODE", "VCPUS", "MEMORY", "ID"].map(String::from)];
    rows.extend(vms.iter().map(|vm| {
        let project = vm.metadata.project.as_ref();
        [
            vm.metadata.name.to_string(),
            project.map(ToString::to_string).unwrap_or_default(),
            vm.status.phase.to_string(),
            vm.status.node.name.to_string(),
            vm.spec.cpu.vcpus.to_string(),
            format!("{} MiB", vm.spec.memory.mib.0),
            vm.metadata.id.clone(),
        ]
    }));
    print!("{}", table(&rows));
}

fn table<const N: usize>(rows: &[[String; N]]) -> String {
    let width = |column: usize| rows.iter().map(|row| row[column].len()).max().unwrap_or(0);
    let widths: Vec<_> = (0..N).map(width).collect();
    let line = |row: &[String; N]| {
        let cells: Vec<_> = (row.iter().zip(&widths))
            .map(|(cell, width)| format!("{cell:width$}"))
            .collect();
        format!("{}\n", cells.join("  ").trim_end())
    };
    rows.iter().map(line).collect()
}

pub fn vm(vm: &Vm) {
    let status = &vm.status;
    let mut lines = vec![
        ("name", vm.metadata.name.to_string()),
        ("id", vm.metadata.id.clone()),
        ("phase", status.phase.to_string()),
        ("wanted", status.desired_power.to_string()),
        ("node", status.node.name.to_string()),
        ("vcpus", vm.spec.cpu.vcpus.to_string()),
        ("memory", format!("{} MiB", vm.spec.memory.mib.0)),
    ];
    lines.extend(
        vm.metadata
            .project
            .iter()
            .map(|project| ("project", project.to_string())),
    );
    lines.extend(status.forwards.iter().map(|forward| {
        let port = format!("{} -> {}", forward.host, forward.guest_port);
        ("forward", port)
    }));
    if let Some(stop) = &status.last_stop {
        lines.push(("stopped", format!("{} ({})", stop.reason, stop.detail)));
    }
    if let Some(lock) = &status.lock {
        lines.push(("busy", format!("{} ({})", lock.reason, lock.operation)));
    }
    for (name, value) in lines {
        println!("{name:8} {value}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_are_as_wide_as_their_widest_cell() {
        let rows = [["A", "B"], ["long", "x"]].map(|row| row.map(String::from));
        assert_eq!(table(&rows), "A     B\nlong  x\n");
    }
}
