//! `openac compile-plugin` compiles a plugin into a module cache that a
//! client of the same build then loads it from: the program and the engine
//! in the client must agree on what the files are called and hold.

use std::process::{Command, Stdio};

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
            // Held open: it ends when its input does.
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .and_then(|mut child| {
                let _input = child.stdin.take();
                child.wait()
            })
            .expect("openac runs")
    };
    let status = compile(&wasm);
    assert!(status.success(), "{status:?}");
    let engine = PluginEngine::with_module_cache(cache.clone());
    engine.module(&wasm).unwrap();
    assert_eq!(engine.module_cache_hits(), 1);

    let status = compile(&root.join("missing.wasm"));
    assert_eq!(status.code(), Some(1), "{status:?}");
    drop(engine);
    let _ = std::fs::remove_dir_all(&root);
}

/// The program ends when its input does, whatever it is busy with: here
/// with reading a plugin that never comes.
#[cfg(unix)]
#[test]
fn it_ends_when_its_client_does() {
    use std::time::{Duration, Instant};

    let root = std::env::temp_dir().join(format!("openac-compile-input-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let wasm = root.join("never.wasm");
    let made = Command::new("mkfifo").arg(&wasm).status().unwrap();
    assert!(made.success());
    let mut child = Command::new(env!("CARGO_BIN_EXE_openac"))
        .arg("compile-plugin")
        .arg(&wasm)
        .arg(root.join("cache"))
        .env("OPENAC_ROOT_DIR", root.join("client"))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let ran = child.try_wait().unwrap().is_none();
    drop(child.stdin.take());
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() && started.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let ended = child.try_wait().unwrap();
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&root);
    assert!(ran, "it waits for the plugin");
    assert_eq!(ended.and_then(|status| status.code()), Some(1));
}
