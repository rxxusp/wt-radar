//! `wt-radar-hub` zero-code gRPC hub server entrypoint.
//!
//! This stub binary is owned by the Hub track.

fn main() {
    println!(
        "wt-radar-hub v{} (protocol v{}, stub)",
        env!("CARGO_PKG_VERSION"),
        wt_radar_proto::PROTOCOL_VERSION
    );
}
