use std::{io, net::TcpListener};

use roost_types::Sha256;

use super::markers::refused;
use super::*;

#[test]
#[ignore = "e2e, requires the stock node package; shows volume.set volume.show volume.delete on any; refuses image.import image.pull on any"]
fn stock_refuses_cli_images_and_allows_a_blank_volume() {
    let lab = Lab::new("stock-images");
    lab.up("vz");
    let daemon = lab.loaded(&lab.state.join("node.plist")).unwrap();
    let local = lab.home.join("blank.raw");
    let raw = [0; 512];
    fs::write(&local, raw).unwrap();
    let sha = Sha256::of(&raw).to_string();
    refused(
        &lab,
        &["image", "import", "refused", local.to_str().unwrap()],
        "image inspection on macOS",
    );
    let origin = TcpListener::bind("127.0.0.1:0").unwrap();
    origin.set_nonblocking(true).unwrap();
    let url = format!("https://{}/image.raw", origin.local_addr().unwrap());
    refused(
        &lab,
        &["image", "pull", "refused", &url, "--sha256", &sha],
        "image inspection on macOS",
    );
    assert_eq!(
        origin.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );

    lab.cli(&["volume", "set", "blank", "--size", "1G"]);
    let blank: roost_api::Volume =
        serde_json::from_value(lab.cli(&["volume", "show", "blank"])).unwrap();
    assert_eq!(blank.spec.size.0, 1);
    lab.cli(&["volume", "delete", "blank"]);
    lab.down();
    lab.wait_unloaded(&daemon);
}
