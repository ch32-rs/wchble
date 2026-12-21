//! Single source for the 128-byte HCI packet ceiling (`hci_packet_128`).

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rustc-check-cfg=cfg(hci_packet_128)");
    let feature = |name: &str| std::env::var_os(name).is_some();
    // CH573 `small-ram` on device, or the host-test stand-in feature.
    if (feature("CARGO_FEATURE_SMALL_RAM") && feature("CARGO_FEATURE_CH573"))
        || feature("CARGO_FEATURE_HCI_PACKET_128")
    {
        println!("cargo::rustc-cfg=hci_packet_128");
    }
}
