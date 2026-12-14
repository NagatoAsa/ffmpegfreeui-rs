//! 数据目录环境变量集成测试。
//!
//! 父测试进程不修改环境：环境相关断言在独立子进程中运行，父进程只通过
//! `Command::env/env_remove` 设置子进程初始环境，避免 libtest 多线程访问环境的竞态。

use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

use ffmpegfreeui_rs_core::settings::{
    CACHE_DIR_NAME, DATA_DIR_ENV, DATA_DIR_ENV_LEGACY, DataPaths, LOG_DIR_NAME, PRESET_DIR_NAME,
    SETTINGS_FILE_NAME, TMP_DIR_NAME, runtime_tmp_dir, runtime_tmp_dir_for_root,
    set_runtime_tmp_dir,
};

const DATA_PATHS_CHILD_ENV: &str = "FFMPEGFREEUI_RS_DATA_PATHS_TEST_CHILD";
const DATA_PATHS_EXPECTED_ENV: &str = "FFMPEGFREEUI_RS_DATA_PATHS_TEST_EXPECTED";
const DATA_PATHS_TEST_NAME: &str = "data_paths_prefers_cli_then_env_then_exe_dir";
const RUNTIME_TMP_CHILD_ENV: &str = "FFMPEGFREEUI_RS_RUNTIME_TMP_TEST_CHILD";
const RUNTIME_TMP_TEST_NAME: &str = "runtime_tmp_dir_uses_registered_dir_or_portable_default";

fn child_command(test_name: &str) -> Command {
    let exe = std::env::current_exe().expect("定位当前测试程序");
    let mut command = Command::new(exe);
    command.args([test_name, "--nocapture", "--test-threads=1"]);
    command
}

fn assert_child_passed(output: &Output, phase: &str) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "数据目录隔离子进程（{phase}）失败\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("1 passed; 0 failed"),
        "数据目录隔离子进程（{phase}）未恰好执行 1 个目标用例\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("系统时间早于 UNIX_EPOCH")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "ffmpegfreeui-rs-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("创建测试临时目录");
    dir
}

#[test]
fn data_paths_prefers_cli_then_env_then_exe_dir() {
    if let Ok(phase) = std::env::var(DATA_PATHS_CHILD_ENV) {
        let expected = PathBuf::from(
            std::env::var_os(DATA_PATHS_EXPECTED_ENV).expect("子进程缺少预期数据目录"),
        );
        match phase.as_str() {
            "new_env" | "legacy_env" => {
                assert_eq!(DataPaths::resolve(None).root, expected);
            }
            "default" => {
                let paths = DataPaths::resolve(None);
                assert_eq!(paths.root, expected);
                assert!(paths.root.ends_with("data"));
                assert!(
                    paths.tmp_dir.ends_with(TMP_DIR_NAME),
                    "便携版运行时临时目录必须在数据目录下：{:?}",
                    paths.tmp_dir
                );
            }
            other => panic!("未知数据目录子进程阶段：{other}"),
        }
        return;
    }

    let cli_dir = unique_temp_dir("data-cli");
    let env_dir = unique_temp_dir("data-env");

    // 1) --data-dir 最优先（resolve 在入口直接返回，不读取环境变量）。
    let paths = DataPaths::resolve(Some(&cli_dir));
    assert_eq!(paths.root, cli_dir);
    assert_eq!(paths.settings_file, cli_dir.join(SETTINGS_FILE_NAME));
    assert_eq!(paths.preset_dir, cli_dir.join(PRESET_DIR_NAME));
    assert_eq!(paths.cache_dir, cli_dir.join(CACHE_DIR_NAME));
    assert_eq!(paths.log_dir, cli_dir.join(LOG_DIR_NAME));
    assert_eq!(paths.tmp_dir, cli_dir.join(TMP_DIR_NAME));
    paths.ensure_dirs().expect("创建数据目录");
    assert!(paths.preset_dir.is_dir());
    assert!(paths.cache_dir.is_dir());
    assert!(paths.log_dir.is_dir());
    assert!(paths.tmp_dir.is_dir(), "ensure_dirs 必须创建运行时临时目录");

    // 2) 环境变量次之（新名与旧名都支持）；每个阶段由子进程的初始环境决定。
    let outputs = [
        (
            "new_env",
            child_command(DATA_PATHS_TEST_NAME)
                .env(DATA_PATHS_CHILD_ENV, "new_env")
                .env(DATA_PATHS_EXPECTED_ENV, &env_dir)
                .env_remove(DATA_DIR_ENV_LEGACY)
                .env(DATA_DIR_ENV, &env_dir)
                .output()
                .expect("启动数据目录新环境变量子进程"),
        ),
        (
            "legacy_env",
            child_command(DATA_PATHS_TEST_NAME)
                .env(DATA_PATHS_CHILD_ENV, "legacy_env")
                .env(DATA_PATHS_EXPECTED_ENV, &env_dir)
                .env_remove(DATA_DIR_ENV)
                .env(DATA_DIR_ENV_LEGACY, &env_dir)
                .output()
                .expect("启动数据目录旧环境变量子进程"),
        ),
        // 3) 都没有时落到可执行文件目录/data。
        (
            "default",
            child_command(DATA_PATHS_TEST_NAME)
                .env(DATA_PATHS_CHILD_ENV, "default")
                .env(DATA_PATHS_EXPECTED_ENV, DataPaths::default_root())
                .env_remove(DATA_DIR_ENV)
                .env_remove(DATA_DIR_ENV_LEGACY)
                .output()
                .expect("启动数据目录默认回退子进程"),
        ),
    ];

    std::fs::remove_dir_all(&cli_dir).ok();
    std::fs::remove_dir_all(&env_dir).ok();
    for (phase, output) in &outputs {
        assert_child_passed(output, phase);
    }
}

#[test]
fn runtime_tmp_dir_uses_registered_dir_or_portable_default() {
    if std::env::var_os(RUNTIME_TMP_CHILD_ENV).is_some() {
        // 未注册时：按可执行文件目录/data（或环境变量数据目录）推导，仍以 tmp 结尾。
        let fallback = runtime_tmp_dir();
        assert!(
            fallback.ends_with(TMP_DIR_NAME),
            "运行时临时目录必须以 tmp 结尾：{fallback:?}"
        );

        // 注册后固定使用注册值（`--data-dir` 场景），且不被后续注册覆盖。
        let registered_root = unique_temp_dir("runtime-registered");
        let registered = runtime_tmp_dir_for_root(&registered_root);
        assert!(set_runtime_tmp_dir(&registered), "首次注册应生效");
        assert_eq!(runtime_tmp_dir(), registered);
        assert!(!set_runtime_tmp_dir(&fallback), "重复注册不应覆盖");
        assert_eq!(runtime_tmp_dir(), registered);
        std::fs::remove_dir_all(&registered_root).ok();
        return;
    }

    let output = child_command(RUNTIME_TMP_TEST_NAME)
        .env(RUNTIME_TMP_CHILD_ENV, "1")
        .env_remove(DATA_DIR_ENV)
        .env_remove(DATA_DIR_ENV_LEGACY)
        .output()
        .expect("启动运行时临时目录隔离子进程");
    assert_child_passed(&output, "runtime_tmp_dir");
}
