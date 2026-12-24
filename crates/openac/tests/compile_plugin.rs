//! `openac compile-plugin` compiles a plugin into a module cache that a
//! client of the same build then loads it from: the program and the engine
//! in the client must agree on what the files are called and hold.

use std::process::Command;

use ac_plugin::PluginEngine;

#[test]
fn a_client_loads_what_the_program_compiled() {
    let root = std::env::temp_dir().join(format!("openac-compile-plugin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    ac_plugin::fixtures::install(&root, "hello");
    let wasm = root.join("hello").join("hello.wasm");
    let cache = root.join("cache");
    let compile = |wasm: &std::path::Path| {
        Command::new(env!("CARGO_BIN_EXE_openac"))
            .arg("compile-plugin")
            .arg(wasm)
            .arg(&cache)
            .env("OPENAC_ROOT_DIR", root.join("client"))
            .output()
            .expect("openac runs")
    };
    let output = compile(&wasm);
    assert!(output.status.success(), "{output:?}");
    let engine = PluginEngine::with_module_cache(cache.clone());
    engine.module(&wasm).unwrap();
    assert_eq!(engine.module_cache_hits(), 1);

    let output = compile(&root.join("missing.wasm"));
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    drop(engine);
    let _ = std::fs::remove_dir_all(&root);
}
