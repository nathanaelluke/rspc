const PROTOCOLS: [&str; 4] = [
    "protocol/collection.proto",
    "protocol/discovery.proto",
    "protocol/playback_settings.proto",
    "protocol/soloist_session.proto",
];

fn main() {
    for file in PROTOCOLS {
        println!("cargo:rerun-if-changed={file}");
    }
    protobuf_codegen::Codegen::new()
        .pure()
        .cargo_out_dir("spotify-protocol")
        .include("protocol")
        .inputs(PROTOCOLS)
        .run_from_script();
}
