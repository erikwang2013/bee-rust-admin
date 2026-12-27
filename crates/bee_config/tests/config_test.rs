// Copyright (c) 2026 erik <erik@erik.xyz> — https://erik.xyz
// The load-path registry is keyed by TypeId with one path per type, so each
// test uses its own struct to stay deterministic under parallel execution.
use bee_config::{Config, ConfigSource};
use serde::Deserialize;

#[derive(Deserialize, Debug, PartialEq, Config)]
struct AppConfig {
    app_name: String,
    http_port: u16,
    run_mode: String,
}

#[derive(Deserialize, Debug, PartialEq, Config)]
struct ReloadConfig {
    app_name: String,
    http_port: u16,
    run_mode: String,
}

#[derive(Deserialize, Debug, PartialEq, Config)]
struct WatchConfig {
    app_name: String,
    http_port: u16,
    run_mode: String,
}

#[derive(Deserialize, Debug, PartialEq, Config)]
struct UnloadedConfig {
    app_name: String,
}

#[derive(Deserialize, Debug, PartialEq, Config)]
struct DualPathConfig {
    app_name: String,
    http_port: u16,
    run_mode: String,
}

#[derive(Deserialize, Debug, PartialEq, Config)]
struct RetryConfig {
    app_name: String,
    http_port: u16,
    run_mode: String,
}

#[derive(Deserialize, Debug, PartialEq, Config)]
struct SlowWriterConfig {
    app_name: String,
    http_port: u16,
    run_mode: String,
}

#[derive(Deserialize, Debug, PartialEq, Config)]
struct OverlayConfig {
    app_name: String,
    http_port: u16,
    run_mode: String,
}

// `#[config(crate = "…")]` resolves the macro's paths through the given path.
#[derive(Deserialize, Debug, PartialEq, Config)]
#[config(crate = "bee_config")]
struct CrateAttrConfig {
    app_name: String,
}

fn write_test_conf(path: &std::path::Path, port: u16, mode: &str) {
    std::fs::write(path, format!("app_name = test-app\nhttp_port = {port}\nrun_mode = {mode}\n"))
        .unwrap();
}

fn temp_dir(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("bee_config_{name}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    (dir.clone(), dir.join("test.conf"))
}

#[test]
fn test_load_ini_config() {
    let cfg = AppConfig::load("tests/fixtures/test.conf").unwrap();
    assert_eq!(cfg.app_name, "test-app");
    assert_eq!(cfg.http_port, 8080);
    assert_eq!(cfg.run_mode, "dev");
}

#[test]
fn test_reload_updates_values() {
    let (dir, path) = temp_dir("reload");
    write_test_conf(&path, 8080, "dev");

    let mut cfg = ReloadConfig::load(&path).unwrap();
    assert_eq!(cfg.http_port, 8080);

    write_test_conf(&path, 9090, "prod");
    cfg.reload().unwrap();
    assert_eq!(cfg.http_port, 9090);
    assert_eq!(cfg.run_mode, "prod");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_reload_without_load_errors() {
    let mut cfg = UnloadedConfig { app_name: "x".into() };
    assert!(matches!(cfg.reload(), Err(bee_config::ConfigError::NotFound(_))));
}

#[test]
fn test_same_type_dual_path_conflict() {
    let (dir, path_a) = temp_dir("conflict_a");
    let path_b = dir.join("other.conf");
    write_test_conf(&path_a, 8080, "dev");
    write_test_conf(&path_b, 9090, "prod");

    DualPathConfig::load(&path_a).unwrap();
    let err = DualPathConfig::load(&path_b).unwrap_err();
    assert!(matches!(err, bee_config::ConfigError::PathConflict(_, _, _)));
    assert!(err.to_string().contains("already loaded from"));

    // Registry still points at the first path: reload() must not silently
    // pick up the second one.
    let mut cfg = DualPathConfig::load(&path_a).unwrap();
    assert_eq!(cfg.http_port, 8080);
    cfg.reload().unwrap();
    assert_eq!(cfg.http_port, 8080);

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_reload_retries_on_half_written_file() {
    let (dir, path) = temp_dir("retry");
    write_test_conf(&path, 8080, "dev");

    let mut cfg = RetryConfig::load(&path).unwrap();
    assert_eq!(cfg.http_port, 8080);

    // Simulate an in-place editor write: file is momentarily truncated
    // (no [default] section -> load fails), then fully rewritten shortly
    // after. reload() must retry instead of surfacing the transient error.
    std::fs::write(&path, "partially written\n").unwrap();
    let path = path.clone();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(10));
        write_test_conf(&path, 9090, "prod");
    });

    cfg.reload().unwrap();
    writer.join().unwrap();
    assert_eq!(cfg.http_port, 9090);
    assert_eq!(cfg.run_mode, "prod");

    std::fs::remove_dir_all(&dir).ok();
}

/// CI run 38841315418 的 flake 现场：writer 线程在极载 runner 上被饿住，重写文件
/// 晚于 reload 的重试窗口 → `MissingKey("default section")`。这里把那个「慢」放大到
/// 400ms 钉住它：窗口 200ms 时本用例必 RED（reload 在 deadline 拿 last_err 返回），
/// 窗口 1s 时 GREEN 且读到新值。
#[test]
fn test_reload_outlasts_a_slow_writer() {
    let (dir, path) = temp_dir("slow_writer");
    write_test_conf(&path, 8080, "dev");

    let mut cfg = SlowWriterConfig::load(&path).unwrap();
    assert_eq!(cfg.http_port, 8080);

    std::fs::write(&path, "partially written\n").unwrap();
    let slow_path = path.clone();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(400));
        write_test_conf(&slow_path, 9090, "prod");
    });

    cfg.reload().unwrap();
    writer.join().unwrap();
    assert_eq!(cfg.http_port, 9090);
    assert_eq!(cfg.run_mode, "prod");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_reload_and_watch() {
    let (dir, path) = temp_dir("watch");
    write_test_conf(&path, 8080, "dev");

    let mut cfg = WatchConfig::load(&path).unwrap();
    assert!(cfg.reload().is_ok());

    // watch() blocks until the file changes; modify it from another thread.
    let path = path.clone();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        write_test_conf(&path, 9090, "prod");
    });
    assert!(cfg.watch().is_ok());
    writer.join().unwrap();

    cfg.reload().unwrap();
    assert_eq!(cfg.http_port, 9090);
    assert_eq!(cfg.run_mode, "prod");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn runmode_section_overrides_default_keys() {
    let (dir, path) = temp_dir("overlay");
    std::fs::write(
        &path,
        "app_name = test-app\nhttp_port = 8080\nrun_mode = dev\nrunmode = prod\n\
         \n[prod]\nhttp_port = 9090\nrun_mode = prod\n\
         \n[test]\nhttp_port = 1000\n",
    )
    .unwrap();

    let cfg = OverlayConfig::load(&path).unwrap();
    assert_eq!(cfg.app_name, "test-app");
    assert_eq!(cfg.http_port, 9090);
    assert_eq!(cfg.run_mode, "prod");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn crate_attribute_resolves_the_config_path() {
    let (dir, path) = temp_dir("crate_attr");
    std::fs::write(&path, "app_name = test-app\n").unwrap();
    let cfg = CrateAttrConfig::load(&path).unwrap();
    assert_eq!(cfg.app_name, "test-app");
    std::fs::remove_dir_all(&dir).ok();
}
