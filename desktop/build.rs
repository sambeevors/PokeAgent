use std::fs;
use std::path::Path;

fn main() {
    // The bundle ships `client/dist` as a resource, and tauri-build refuses to
    // run when a resource path is missing. On a checkout where the client
    // hasn't been built yet, give it an empty one so the crate still compiles
    // (`cargo clippy --workspace`); `bun run desktop` and `bun run package`
    // build the client before they get here.
    let client_dist = Path::new(env!("CARGO_MANIFEST_DIR")).join("../client/dist");
    if !client_dist.exists() {
        let _ = fs::create_dir_all(&client_dist);
    }
    tauri_build::build();
}
