//! 任务/步骤状态机集成测试：任务/步骤状态机、能力矩阵、执行令牌与重置语义。
//!
//! 语义逐条对照 3FUI `编码任务_v6`（`功能/编码任务_v6.vb`）。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::preset::{CommandStage, PresetV6};
use ffmpegfreeui_rs_core::queue::progress::Progress;
use ffmpegfreeui_rs_core::queue::{
    ExecToken, RestoredProcess, Step, StepState, Task, TaskFailureSummary, TaskId, TaskSnapshot,
    TaskState, TaskTimer, stage_display_name,
};

fn new_task() -> Task {
    Task::new_preset("/videos/输入 测试.mp4", PresetV6::default())
}

/// 走到「已完成」的任务（begin → mark_completed → finish）。
fn completed_task() -> Task {
    let mut task = new_task();
    let token = task.begin_execution();
    assert!(token.is_valid());
    assert!(task.mark_completed());
    assert!(task.finish_execution(token));
    task
}

/// 走到「已停止」的任务（begin → request_stop → finish）。
fn stopped_task() -> Task {
    let mut task = new_task();
    let token = task.begin_execution();
    assert!(task.request_stop());
    assert!(task.finish_execution(token));
    task
}

/// 走到「错误」的任务（begin → mark_failed → finish）。
fn failed_task() -> Task {
    let mut task = new_task();
    let token = task.begin_execution();
    assert!(task.mark_failed());
    assert!(task.finish_execution(token));
    task
}

#[test]
fn capability_matrix_matches_3fui() {
    // 能力矩阵：[可移除, 可重置, 可停止, 可排序, 可自动开始, 可开始]
    // 除「已停止」外，所有任务保持 allow_auto_start=true（3FUI 默认允许自动启动）。
    let pending = new_task();

    let mut running = new_task();
    let _running_token = running.begin_execution();
    let mut paused = new_task();
    let _paused_token = paused.begin_execution();
    assert!(paused.pause());

    let completed = completed_task();
    let stopped = stopped_task();
    let failed = failed_task();

    let cases: [(&Task, TaskState, bool, [bool; 6]); 6] = [
        (
            &pending,
            TaskState::Pending,
            false,
            [true, false, false, true, true, true],
        ),
        (
            &running,
            TaskState::Running,
            true,
            [false, false, true, false, false, false],
        ),
        (
            &paused,
            TaskState::Paused,
            true,
            [false, false, true, false, false, false],
        ),
        (
            &completed,
            TaskState::Completed,
            false,
            [true, true, false, true, false, false],
        ),
        // 3FUI 原公式：停止清理结束后「已实际开始」标记被清零，
        // 因此已停止任务重新满足「可自动开始」。「停止不自动重启」由
        // 队列引擎在停止时关闭 allow_auto_start 实现；此处仍按 3FUI 公式断言。
        (
            &stopped,
            TaskState::Stopped,
            false,
            [true, true, false, true, true, false],
        ),
        (
            &failed,
            TaskState::Error,
            false,
            [true, true, true, true, false, false],
        ),
    ];

    for (task, state, executing, expected) in cases {
        assert_eq!(task.state, state, "状态断言：{state:?}");
        assert_eq!(task.is_executing(), executing, "执行标记：{state:?}");
        assert_eq!(task.can_remove(), expected[0], "can_remove：{state:?}");
        assert_eq!(task.can_reset(), expected[1], "can_reset：{state:?}");
        assert_eq!(task.can_stop(), expected[2], "can_stop：{state:?}");
        assert_eq!(task.can_sort(), expected[3], "can_sort：{state:?}");
        assert_eq!(
            task.can_auto_start(),
            expected[4],
            "can_auto_start：{state:?}"
        );
        assert_eq!(task.can_start(), expected[5], "can_start：{state:?}");
    }

    // allow_auto_start=false 时即使从未开始也不可自动开始。
    let mut blocked = new_task();
    blocked.allow_auto_start = false;
    assert!(!blocked.can_auto_start());

    // 六种任务状态全部覆盖。
    assert_eq!(TaskState::ALL.len(), 6);
}

#[test]
fn begin_execution_only_from_pending() {
    let mut task = new_task();
    assert_eq!(task.state, TaskState::Pending);
    assert!(task.can_start());
    assert!(!task.is_executing());
    assert!(!task.has_actually_started());

    let token = task.begin_execution();
    assert!(token.is_valid());
    assert_eq!(task.state, TaskState::Running);
    assert!(task.is_executing());
    assert!(task.has_actually_started());
    assert!(!task.manual_stop);
    assert!(task.elapsed.is_running(), "开始执行后计时开始");

    // 执行中再次开始无效（不改变状态）。
    assert_eq!(task.begin_execution(), ExecToken::INVALID);
    assert_eq!(task.state, TaskState::Running);

    // 收尾后状态仍为「正在处理」（由阶段循环决定终态），不能再次开始。
    assert!(task.finish_execution(token));
    assert!(!task.is_executing());
    assert_eq!(task.begin_execution(), ExecToken::INVALID);

    // 已完成 → 不可开始；重置回未处理后可以。
    assert!(task.mark_completed());
    assert_eq!(task.begin_execution(), ExecToken::INVALID);
    task.reset(false);
    assert_eq!(task.state, TaskState::Pending);
    assert!(task.can_start());
    assert!(task.begin_execution().is_valid());
}

#[test]
fn stale_token_rejected() {
    let mut task = new_task();
    let first = task.begin_execution();
    assert!(task.is_current_execution(first));

    // 重复收尾被拒绝。
    assert!(task.finish_execution(first));
    assert!(!task.finish_execution(first));
    assert!(!task.is_current_execution(first));

    // 新一轮执行：旧令牌必须被拒绝，不能写坏新执行状态。
    assert!(task.mark_completed());
    task.reset(false);
    let second = task.begin_execution();
    assert!(second.is_valid());
    assert_ne!(second, first);
    assert!(!task.finish_execution(first), "旧执行令牌不得写回新执行");
    assert!(task.is_current_execution(second));
    assert!(task.finish_execution(second));
    assert!(!task.finish_execution(second));

    // 无效令牌永远被拒绝。
    assert!(!task.finish_execution(ExecToken::INVALID));
}

#[test]
fn reset_keeps_explicit_output_clears_auto_named() {
    // 显式输出：重置后保留（keep_output=false 只清自动命名输出）。
    let mut task = completed_task();
    task.output = PathBuf::from("/outputs/显式 输出.mkv");
    task.output_auto_named = false;
    task.steps.push(Step::new(
        CommandStage::NormalSingle,
        "ffmpeg -i in.mp4 out.mkv",
    ));
    task.current_step = 0;
    task.input_size = 1024;
    task.media_duration = Some(60.0);
    task.log.append("编码", "some log", false);
    assert!(task.can_reset());

    task.reset(false);
    assert_eq!(task.state, TaskState::Pending);
    assert_eq!(task.output, PathBuf::from("/outputs/显式 输出.mkv"));
    assert!(!task.output_auto_named);
    assert!(task.steps.is_empty());
    assert_eq!(task.current_step, -1);
    assert!(task.log.is_empty());
    assert_eq!(task.progress, Progress::default());
    assert_eq!(task.input_size, 0);
    assert_eq!(task.media_duration, None);
    assert!(!task.is_executing());
    assert!(!task.has_actually_started());
    assert!(!task.elapsed.is_running());

    // 自动命名输出：重置后清空路径与标记。
    let mut task = completed_task();
    task.output = PathBuf::from("/outputs/自动 命名.mkv");
    task.output_auto_named = true;
    task.reset(false);
    assert!(task.output.as_os_str().is_empty());
    assert!(!task.output_auto_named);

    // keep_output=true：自动命名输出也保留。
    let mut task = completed_task();
    task.output = PathBuf::from("/outputs/自动 命名.mkv");
    task.output_auto_named = true;
    task.reset(true);
    assert_eq!(task.output, PathBuf::from("/outputs/自动 命名.mkv"));
    assert!(task.output_auto_named);

    // 不可重置状态：重置为无操作（执行中/未处理）。
    let mut task = new_task();
    task.output = PathBuf::from("/outputs/explicit.mkv");
    task.reset(false);
    assert_eq!(task.state, TaskState::Pending);
    assert_eq!(task.output, PathBuf::from("/outputs/explicit.mkv"));

    let mut task = new_task();
    let _token = task.begin_execution();
    task.steps
        .push(Step::new(CommandStage::NormalSingle, "cmd"));
    task.reset(false);
    assert_eq!(task.state, TaskState::Running, "执行中不可重置");
    assert_eq!(task.steps.len(), 1);
}

#[test]
fn pause_resume_and_stop_follow_3fui() {
    let mut task = new_task();
    assert!(!task.pause(), "未处理任务不可暂停");
    assert!(!task.request_stop(), "未处理任务不可停止");

    let token = task.begin_execution();
    assert!(task.can_pause());
    assert!(task.pause());
    assert_eq!(task.state, TaskState::Paused);
    assert!(!task.elapsed.is_running(), "暂停时计时冻结");
    assert!(task.can_resume());
    assert!(task.can_stop());

    assert!(task.resume());
    assert_eq!(task.state, TaskState::Running);
    assert!(task.elapsed.is_running());

    // 停止：执行中 → 返回 true（引擎需等待清理），状态已停止、手动停止标记。
    assert!(task.request_stop());
    assert_eq!(task.state, TaskState::Stopped);
    assert!(task.manual_stop);
    assert!(task.is_stop_requested());

    // 停止清理完成：已实际开始标记被清零（3FUI 语义）。
    assert!(task.finish_execution(token));
    assert!(!task.is_executing());
    assert!(!task.has_actually_started());
    assert!(!task.is_stop_requested());
    assert!(!task.elapsed.is_running());

    // 已停止任务可重置。
    assert!(task.can_reset());
    task.reset(false);
    assert_eq!(task.state, TaskState::Pending);
    assert!(!task.manual_stop);

    // 非执行中任务的停止：只标记状态，返回 false（无需等待清理）。
    let mut error_task = failed_task();
    assert!(!error_task.request_stop(), "非执行中的停止无需等待清理");
    assert_eq!(error_task.state, TaskState::Stopped);
    assert!(!error_task.is_executing());
}

#[test]
fn task_id_and_display_name() {
    let first = TaskId::new();
    let second = TaskId::new();
    assert_ne!(first, second);
    assert_eq!(first.as_str().len(), 32, "3FUI GUID N 格式长度");
    assert!(first.as_str().bytes().all(|byte| byte.is_ascii_hexdigit()));

    let task = Task::new_preset("/videos/输入 文件.mkv", PresetV6::default());
    assert_eq!(task.id.as_str().len(), 32);
    assert_eq!(task.display_name(), "输入 文件.mkv");
    assert_eq!(task.state, TaskState::Pending);
    assert!(task.preset.is_some());
    assert!(task.command_line.is_none());

    let mut task = task;
    task.name = "自定义任务名".to_owned();
    assert_eq!(task.display_name(), "自定义任务名");

    let command_task = Task::new_command_line(
        "混流任务",
        vec!["ffmpeg".to_owned(), "-i".to_owned(), "a.mp4".to_owned()],
    );
    assert_eq!(command_task.display_name(), "混流任务");
    assert_eq!(
        command_task.command_line,
        Some(vec![
            "ffmpeg".to_owned(),
            "-i".to_owned(),
            "a.mp4".to_owned()
        ])
    );
    assert!(command_task.preset.is_none());
    assert_eq!(command_task.id.as_str().len(), 32);
}

#[test]
fn states_serde_accept_number_and_names() {
    // 写出统一为 3FUI 数值。
    assert_eq!(serde_json::to_string(&TaskState::Completed).unwrap(), "10");
    assert_eq!(serde_json::to_string(&TaskState::Pending).unwrap(), "0");
    // 读取兼容数字、英文成员名、中文名。
    assert_eq!(
        serde_json::from_str::<TaskState>("99").unwrap(),
        TaskState::Error
    );
    assert_eq!(
        serde_json::from_str::<TaskState>("\"Running\"").unwrap(),
        TaskState::Running
    );
    assert_eq!(
        serde_json::from_str::<TaskState>("\"已暂停\"").unwrap(),
        TaskState::Paused
    );
    assert_eq!(
        serde_json::from_str::<TaskState>("\"error\"").unwrap(),
        TaskState::Error
    );
    assert!(serde_json::from_str::<TaskState>("\"不存在的状态\"").is_err());

    // 未知数值不 panic，回退「错误」。
    assert_eq!(TaskState::from_i32(123), TaskState::Error);
    assert_eq!(TaskState::from_i32(20), TaskState::Stopped);
    assert_eq!(TaskState::ALL.len(), 6);
    assert_eq!(TaskState::default(), TaskState::Pending);
    assert_eq!(TaskState::Error.label_zh(), "错误");
    assert!(TaskState::Running.is_running_like());
    assert!(!TaskState::Completed.is_running_like());
    assert!(TaskState::Completed.is_terminal());
    assert!(!TaskState::Pending.is_terminal());

    // 步骤状态（没有「已暂停」）。
    assert_eq!(serde_json::to_string(&StepState::Stopped).unwrap(), "20");
    assert_eq!(
        serde_json::from_str::<StepState>("10").unwrap(),
        StepState::Completed
    );
    assert_eq!(
        serde_json::from_str::<StepState>("\"Running\"").unwrap(),
        StepState::Running
    );
    assert_eq!(StepState::ALL.len(), 5);
    assert_eq!(StepState::from_i32(99), StepState::Error);
    assert_eq!(StepState::from_i32(2), StepState::Error, "未知数值回退错误");
}

#[test]
fn step_stage_display_names_and_output_cache() {
    assert_eq!(stage_display_name(CommandStage::NormalSingle), "编码");
    assert_eq!(
        stage_display_name(CommandStage::ProbeDuration),
        "ffprobe 获取时长"
    );
    assert_eq!(
        stage_display_name(CommandStage::TwoPassFirst),
        "二次编码 1/2"
    );
    assert_eq!(
        stage_display_name(CommandStage::TwoPassSecond),
        "二次编码 2/2"
    );
    assert_eq!(stage_display_name(CommandStage::Unknown(42)), "编码");

    let mut step = Step::new(CommandStage::TwoPassFirst, "ffmpeg -y ...");
    assert_eq!(step.display_name, "二次编码 1/2");
    assert_eq!(step.state, StepState::Pending);
    assert!(step.output_cache.is_empty());
    assert_eq!(step.output_cache_text(), "");
    assert_eq!(step.exit_code, None);

    // 输出缓存上限：超过 2000 行时清到 1000 行，之后继续增长。
    for index in 0..2500 {
        step.push_output_line(format!("第 {index} 行"));
    }
    assert_eq!(step.output_cache.len(), 1499);
    assert!(step.output_cache.last().expect("有输出").contains("2499"));
    assert!(
        !step
            .output_cache
            .first()
            .expect("有输出")
            .contains("第 0 行")
    );

    // 当前步骤访问。
    let mut task = new_task();
    assert!(task.current_step_ref().is_none());
    task.steps
        .push(Step::new(CommandStage::NormalSingle, "cmd"));
    task.current_step = 0;
    assert_eq!(
        task.current_step_ref().expect("有当前步骤").command_line,
        "cmd"
    );
    assert!(task.current_step_mut().is_some());
    task.current_step = 5;
    assert!(task.current_step_ref().is_none());
}

#[test]
fn task_timer_freezes_on_pause() {
    let mut timer = TaskTimer::new();
    assert!(!timer.is_running());
    assert_eq!(timer.elapsed(), Duration::ZERO);

    timer.start();
    assert!(timer.is_running());
    std::thread::sleep(Duration::from_millis(5));
    let first = timer.elapsed();
    assert!(first > Duration::ZERO);

    timer.stop();
    assert!(!timer.is_running());
    let frozen = timer.elapsed();
    assert!(frozen >= first);
    std::thread::sleep(Duration::from_millis(5));
    assert_eq!(timer.elapsed(), frozen, "停止后耗时不再增长");

    timer.restart();
    assert!(timer.is_running());
    assert!(timer.elapsed() < Duration::from_millis(100));

    timer.reset();
    assert!(!timer.is_running());
    assert_eq!(timer.elapsed(), Duration::ZERO);
}

#[test]
fn task_preset_shared_arc_ptr_eq() {
    let snapshot = Arc::new(PresetV6::default());
    let first = Task::new_preset("/videos/一.mp4", Arc::clone(&snapshot));
    let second = Task::new_preset("/videos/二.mp4", Arc::clone(&snapshot));

    assert!(
        Arc::ptr_eq(
            first.preset.as_ref().expect("预设任务应有预设"),
            second.preset.as_ref().expect("预设任务应有预设"),
        ),
        "同批任务必须共享同一预设快照（Arc 指针相等）"
    );
    assert_eq!(
        Arc::strong_count(&snapshot),
        3,
        "两个任务 + 测试持有者共享同一 Arc"
    );
    assert_eq!(first.ffmpeg_feature, FfmpegFeature::PrimaryEncode);
    assert_eq!(second.ffmpeg_feature, FfmpegFeature::PrimaryEncode);

    // 替换单个任务的快照只影响该任务，其他任务继续持有旧快照。
    let replacement = Arc::new(PresetV6 {
        output_container: ".mkv".to_owned(),
        ..PresetV6::default()
    });
    let mut first = first;
    assert!(first.replace_preset_snapshot(Arc::clone(&replacement)));
    assert!(Arc::ptr_eq(
        first.preset.as_ref().expect("替换后应有预设"),
        &replacement
    ));
    assert!(Arc::ptr_eq(
        second.preset.as_ref().expect("另一任务仍持有旧快照"),
        &snapshot
    ));
    assert_eq!(Arc::strong_count(&snapshot), 2);
}

#[test]
fn apply_preset_replaces_snapshot_and_clears_state() {
    let original = Arc::new(PresetV6::default());
    let mut task = Task::new_preset("/videos/输入.mp4", Arc::clone(&original));
    task.output = PathBuf::from("/videos/自动输出.mkv");
    task.output_auto_named = true;
    task.steps
        .push(Step::new(CommandStage::NormalSingle, "ffmpeg -y ..."));
    task.current_step = 0;
    task.media_duration = Some(60.0);
    task.progress.percent = 0.5;
    task.progress.percent_text = "50%".to_owned();
    task.failure = Some(TaskFailureSummary::SpawnFailed);
    task.revision = 7;

    let replacement = Arc::new(PresetV6 {
        video_encoder_codec: "libx264".to_owned(),
        ..PresetV6::default()
    });
    assert!(task.apply_preset(Arc::clone(&replacement)));
    assert!(Arc::ptr_eq(
        task.preset.as_ref().expect("应用后应有预设"),
        &replacement
    ));
    assert!(
        task.output.as_os_str().is_empty(),
        "自动命名输出应被清空以按新预设重算"
    );
    assert!(!task.output_auto_named);
    assert!(task.steps.is_empty());
    assert_eq!(task.current_step, -1);
    assert_eq!(task.media_duration, None);
    assert_eq!(task.progress, Progress::default());
    assert_eq!(task.failure, None, "替换预设应清掉旧瞬态失败");
    assert_eq!(task.revision, 8, "替换预设只递增一次展示修订号");
    assert_eq!(task.state, TaskState::Pending);

    // 显式输出（非自动命名）永远保留。
    task.output = PathBuf::from("/videos/手动输出.mkv");
    task.output_auto_named = false;
    let explicit = Arc::new(PresetV6::default());
    assert!(task.replace_preset_snapshot(Arc::clone(&explicit)));
    assert_eq!(task.output, PathBuf::from("/videos/手动输出.mkv"));
    assert!(!task.output_auto_named);

    // 仅未处理且未执行的任务可替换。
    let mut running = Task::new_preset("/videos/运行中.mp4", Arc::clone(&original));
    let token = running.begin_execution();
    assert!(token.is_valid());
    let before = running.preset.clone();
    assert!(!running.apply_preset(Arc::clone(&replacement)));
    assert!(Arc::ptr_eq(
        before.as_ref().expect("原预设"),
        running.preset.as_ref().expect("拒绝后应保留原预设")
    ));
    let mut completed = new_task();
    let token = completed.begin_execution();
    assert!(completed.mark_completed());
    assert!(completed.finish_execution(token));
    let before = completed.preset.clone();
    assert!(!completed.apply_preset(Arc::clone(&replacement)));
    assert!(Arc::ptr_eq(
        before.as_ref().expect("原预设"),
        completed.preset.as_ref().expect("非未处理任务不得替换")
    ));
}

#[test]
fn restored_process_exposes_start_time_utc_ms() {
    let process = RestoredProcess {
        pid: 4242,
        start_ticks: 77,
        boot_id: "test-boot".to_owned(),
        start_time_utc_ms: Some(1_700_000_000_123),
        saved_output_kb: 512,
    };
    let mut task = Task::new_command_line("恢复任务", vec!["ffmpeg".to_owned()]);
    task.state = TaskState::Running;
    task.saved_process = Some(process.clone());
    // 保存快照按 3FUI 约定用进度输出大小覆盖 `saved_output_kb`。
    task.progress.size_kb = 512;

    let snapshot = TaskSnapshot::from_task(&task);
    assert_eq!(snapshot.restored, Some(process.clone()));
    assert_eq!(
        snapshot
            .restored
            .as_ref()
            .and_then(|restored| restored.start_time_utc_ms),
        Some(1_700_000_000_123),
        "TaskSnapshot 应保留进程绝对启动时间"
    );

    // v2 快照 JSON 往返保留新字段；旧 v2 文件缺少该字段时回退 None。
    let json = serde_json::to_string(&snapshot).expect("序列化 TaskSnapshot");
    assert!(json.contains("\"start_time_utc_ms\":1700000000123"));
    let decoded: TaskSnapshot = serde_json::from_str(&json).expect("反序列化 TaskSnapshot");
    assert_eq!(decoded.restored, Some(process.clone()));
    assert_eq!(decoded.to_task().saved_process, Some(process));
    let legacy: RestoredProcess = serde_json::from_str(
        r#"{"pid":1,"start_ticks":2,"boot_id":"old-boot","saved_output_kb":3}"#,
    )
    .expect("旧 JSON 应可读取");
    assert_eq!(legacy.start_time_utc_ms, None);
    assert_eq!(legacy.saved_output_kb, 3);
}
