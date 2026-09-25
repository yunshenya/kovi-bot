//! TurnGate 完成度分类器宿主运行时 (Phase 2 接线, doc §8.2/§9)。
//!
//! `[model.turn_gate]` (disabled/shadow/active) 控制参与方式:
//! - active:TurnGate 优先决定 flush/hold;请先看 bootstrap 日志确认已加载
//!   校验后的 bundle;abstain 或引擎不可用时回退现有 lexical + MiniMind 路径;
//! - shadow:路由保持现有路径,但记录 TurnGate 决策与现有路径的分歧
//!   (Phase 3 上 response head 前需要这些指标);
//! - disabled:完全不参与。
//!
//! 加载失败绝不阻断 Core (doc §6):引擎保持不可用,completion 回退现有
//! 路径;bundle 变更后重启进程即可重新加载。

use crate::config;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use yunxi_core::{
    InputCompletion, ResponseOutput, TurnCompletion, TurnGateEngine, TurnGateInput,
    TurnGateMetrics, TurnScope,
};

static HOST_RUNTIME: OnceLock<Arc<TurnGateHostRuntime>> = OnceLock::new();

/// 供测试/校准直接调用:TurnGate 决策 → coalescer 的 InputCompletion 语义。
#[must_use]
pub(crate) const fn map_completion(decision: TurnCompletion) -> InputCompletion {
    match decision {
        TurnCompletion::FlushNow => InputCompletion::Complete,
        TurnCompletion::HoldForMore => InputCompletion::Incomplete,
        // Abstain 不是类别;调用方必须先走回退路径,这里永远不应到达。
        TurnCompletion::Abstain => InputCompletion::Incomplete,
    }
}

pub(crate) struct TurnGateHostRuntime {
    engine: StdMutex<Option<Arc<TurnGateEngine>>>,
    metrics: TurnGateMetrics,
    legacy_complete: AtomicU64,
    legacy_incomplete: AtomicU64,
    split: AtomicU64,
    mode_active: bool,
    mode_shadow: bool,
    asset_dir: PathBuf,
}

impl TurnGateHostRuntime {
    /// 用 `[model.turn_gate]` 配置加载 bundle;失败 fail-soft,仅记录日志。
    pub(crate) fn install() -> Arc<Self> {
        let turn_gate_cfg = config::get().model().turn_gate().clone();
        let runtime = Arc::new(Self {
            engine: StdMutex::new(None),
            metrics: TurnGateMetrics::default(),
            legacy_complete: AtomicU64::new(0),
            legacy_incomplete: AtomicU64::new(0),
            split: AtomicU64::new(0),
            mode_active: turn_gate_cfg.enabled() && turn_gate_cfg.mode() == "active",
            mode_shadow: turn_gate_cfg.enabled() && turn_gate_cfg.mode() == "shadow",
            asset_dir: PathBuf::from(turn_gate_cfg.asset_dir()),
        });
        runtime.load_engine();
        kovi::log::info!(
            "[TURNGATE] completion gate: mode={} engine_available={}",
            turn_gate_cfg.mode(),
            runtime.engine_available(),
        );
        HOST_RUNTIME.set(Arc::clone(&runtime)).unwrap_or(());
        HOST_RUNTIME.get().cloned().unwrap_or(runtime)
    }

    /// 线程安全地加载/重载权重,返回是否成功 (失败保持旧引擎,见 doc §6)。
    pub(crate) fn load_engine(&self) -> bool {
        match TurnGateEngine::load_from_path(&self.asset_dir) {
            Ok(engine) => {
                kovi::log::info!(
                    "[TURNGATE] bundle 已加载: model_version={} feature_version={} dir={:?}",
                    engine.model_version(),
                    engine.feature_signature(),
                    self.asset_dir,
                );
                *self.engine.lock().expect("turn gate engine lock") = Some(Arc::new(engine));
                true
            }
            Err(error) => {
                kovi::log::info!("[TURNGATE] bundle 不可用 (回退 lexical+MiniMind): {error}");
                false
            }
        }
    }

    /// `install()` 时冻结、本次进程真正在用的参与模式。
    pub(crate) const fn effective_mode(&self) -> &'static str {
        if self.mode_active {
            "active"
        } else if self.mode_shadow {
            "shadow"
        } else {
            "disabled"
        }
    }

    pub(crate) fn engine_available(&self) -> bool {
        self.engine
            .lock()
            .expect("turn gate engine lock")
            .as_ref()
            .is_some_and(|engine| engine.available())
    }

    /// 决策线 (doc §8.2 第 4 条):TurnGate 有高置信度决策时优先,否则调用
    /// `legacy` (现有 lexical + MiniMind 路径)。shadow 模式下路由始终走
    /// legacy,但记录 TurnGate 决策与分歧。
    pub(crate) async fn classify_completion<F, Fut>(
        &self,
        input: &TurnGateInput,
        legacy: F,
    ) -> InputCompletion
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = InputCompletion>,
    {
        self.metrics.record_request();
        let engine = self.engine.lock().expect("turn gate engine lock").clone();
        let turn_gate_decision = engine
            .as_ref()
            .map(|engine| engine.classify_completion(input));
        let decide = matches!(
            turn_gate_decision,
            Some(ref output) if output.decision != TurnCompletion::Abstain
        );

        if !self.mode_active || !decide {
            let legacy_decision = legacy().await;
            self.record_legacy(&legacy_decision);
            if let Some(output) = turn_gate_decision.as_ref() {
                self.metrics.record_completion(output);
                let turned = map_completion(output.decision);
                if turned != legacy_decision {
                    self.split.fetch_add(1, Ordering::Relaxed);
                    kovi::log::debug!(
                        "Yunxi TurnGate completion split: gate={:?} legacy={:?} mode={}",
                        output.decision,
                        legacy_decision,
                        if self.mode_shadow {
                            "shadow"
                        } else {
                            "fallback"
                        },
                    );
                }
            } else {
                kovi::log::trace!("Yunxi TurnGate engine unavailable, using legacy completion");
            }
            return legacy_decision;
        }

        let output = turn_gate_decision.expect("decide requires a TurnGate output");
        self.metrics.record_completion(&output);
        let completion = map_completion(output.decision);
        kovi::log::debug!(
            "Yunxi TurnGate completion: decision={:?} confidence={:.3}",
            output.decision,
            output.confidence,
        );
        completion
    }

    /// Phase 4 门控:response_mode=active 且引擎可用时才把 response head
    /// 的 Ignore/Wait 当作"不该发"约束(Abstain/无 bundle 走现有管线)。
    pub(crate) fn response_gate_active(&self) -> bool {
        config::get().model().turn_gate().response_mode() == "active" && self.engine_available()
    }

    /// Phase 3 影子:取 response head 决策,不改变路由。bundle 不可用或
    /// `[model.turn_gate].response_mode=disabled` 时返回 None。
    pub(crate) fn classify_response_shadow(&self, input: &TurnGateInput) -> Option<ResponseOutput> {
        if config::get().model().turn_gate().response_mode() == "disabled" {
            return None;
        }
        let engine = self.engine.lock().expect("turn gate engine lock").clone()?;
        if !engine.available() {
            return None;
        }
        Some(engine.classify_response(input))
    }

    fn record_legacy(&self, completion: &InputCompletion) {
        match completion {
            InputCompletion::Complete => {
                self.legacy_complete.fetch_add(1, Ordering::Relaxed);
            }
            InputCompletion::Incomplete => {
                self.legacy_incomplete.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    #[cfg(test)]
    fn deployment_healthy(&self) -> bool {
        self.engine_available() && self.mode_active
    }
}

/// 供测试验证部署健康语义(engine 可用且 active 才算真正接管)。
/// 安装并加载 TurnGate bundle (bridge 启动时调用一次)。
pub(crate) fn install() -> Arc<TurnGateHostRuntime> {
    TurnGateHostRuntime::install()
}

/// `#turn-gate-status` 报告:引擎/模式/指标 + response head 影子分歧。
/// `completion_metrics:` 那一行的内容。
///
/// **抽成纯函数是为了它能被用例钉住**：`turn_gate_status_report` 要先装进程级运行时，
/// 而测试里装不了（它读配置、加载 bundle），报告会直接返回「运行时未安装」。
///
/// 这三个计数器（`split` / `legacy_*`）此前**只写不读**，而模块自己的文档写着它们
/// 正是「Phase 3 上 response head 之前需要的指标」——`split` 尤其是：它是唯一能回答
/// 「这道门到底有没有在改变行为」的读数（`legacy_*` 是旧路径的分布，两者一比才知道
/// 分歧有多大）。只写不读的计数器等于没有这个读数。
fn completion_metrics_line(
    requests: u64,
    flush: u64,
    hold: u64,
    abstain: u64,
    split: u64,
    legacy_complete: u64,
    legacy_incomplete: u64,
) -> String {
    format!(
        "completion_metrics: requests={requests} flush={flush} hold={hold} abstain={abstain} \
         split={split} legacy_complete={legacy_complete} legacy_incomplete={legacy_incomplete}"
    )
}

pub(crate) fn turn_gate_status_report() -> String {
    let Some(runtime) = get() else {
        return "[TURNGATE] 运行时未安装".to_owned();
    };
    let turn_gate_cfg = config::get().model().turn_gate().clone();
    // completion 报**本次进程实际生效**的模式，不是配置里的。`mode_active/mode_shadow`
    // 是 `install()` 时冻结的，而 `model.turn_gate` 又在 RESTART_SECTIONS 里（改配置
    // 要重启）——只读配置的话，"存盘 + reload 不重启"之后这里会说 completion=active
    // 而实际仍走 legacy，等于状态命令在骗人。response_mode 本来就是实时读的。
    let completion = runtime.effective_mode();
    let response = turn_gate_cfg.response_mode();
    let engine = runtime
        .engine
        .lock()
        .expect("turn gate engine lock")
        .clone();
    let mut lines = vec![
        format!("[TURNGATE] completion={completion} response={response}"),
        format!(
            "engine_available={} bundle_dir={:?}",
            runtime.engine_available(),
            runtime.asset_dir,
        ),
    ];
    if turn_gate_cfg.mode() != completion {
        lines.push(format!(
            "配置里 completion={}，本次进程生效的是 {completion}（model.turn_gate 改动需重启）",
            turn_gate_cfg.mode()
        ));
    }
    if let Some(engine) = engine {
        lines.push(format!(
            "model_version={} feature_version={}",
            engine.model_version(),
            engine.feature_signature(),
        ));
    }
    let metrics = runtime.metrics.snapshot();
    lines.push(completion_metrics_line(
        metrics.requests,
        metrics.completion_flush,
        metrics.completion_hold,
        metrics.completion_abstain,
        runtime.split.load(Ordering::Relaxed),
        runtime.legacy_complete.load(Ordering::Relaxed),
        runtime.legacy_incomplete.load(Ordering::Relaxed),
    ));
    for (label, scope) in [("private", TurnScope::Private), ("group", TurnScope::Group)] {
        let s = super::turn_gate_shadow::summary(scope);
        lines.push(format!(
            "shadow[{label}]: gate_reply={} gate_silent={} gate_abstain={} actual_replied={} actual_silent={} fp_would_reply_but_silent={} fn_would_silent_but_replied={} agreed={}",
            s.gate_reply,
            s.gate_silent,
            s.gate_abstain,
            s.actual_replied,
            s.actual_silent,
            s.would_reply_but_silent,
            s.would_silent_but_replied,
            s.agreed,
        ));
    }
    lines.join("\n")
}

pub(crate) fn get() -> Option<Arc<TurnGateHostRuntime>> {
    HOST_RUNTIME.get().cloned()
}

/// 全局查询(handler 内无 runtime 句柄时使用)。
pub(crate) fn response_gate_active_global() -> bool {
    get().is_some_and(|runtime| runtime.response_gate_active())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_mapping_is_lossless_for_confident_decisions() {
        assert!(matches!(
            map_completion(TurnCompletion::FlushNow),
            InputCompletion::Complete
        ));
        assert!(matches!(
            map_completion(TurnCompletion::HoldForMore),
            InputCompletion::Incomplete
        ));
    }

    #[test]
    fn load_engine_fail_soft_when_dir_missing() {
        // 构造一个仅缺 bundle 的运行时:load 返回 false,引擎不可用。
        let runtime = TurnGateHostRuntime {
            engine: StdMutex::new(None),
            metrics: TurnGateMetrics::default(),
            legacy_complete: AtomicU64::new(0),
            legacy_incomplete: AtomicU64::new(0),
            split: AtomicU64::new(0),
            mode_active: true,
            mode_shadow: false,
            asset_dir: PathBuf::from("/definitely/not/a/bundle/dir"),
        };
        assert!(!runtime.load_engine());
        assert!(!runtime.deployment_healthy());
    }

    /// **三个只写不读的计数器要真的被读出来。**
    ///
    /// `split` 是唯一能回答「这道门到底有没有在改变行为」的读数——`legacy_*` 是旧路径
    /// 的分布，两者一比才知道分歧有多大。模块自己的文档写着它们是「Phase 3 上
    /// response head 之前需要的指标」，而状态报告里此前一个都没打。
    ///
    /// 变异对照：把 `split=` / `legacy_complete=` / `legacy_incomplete=` 从
    /// `completion_metrics:` 那一行删掉 ⇒ 这条红。
    #[test]
    fn the_status_report_surfaces_the_split_counters() {
        // 用**非零且互不相同**的数：全 0 的话，"打出来了"与"打的是别的东西"
        // 看起来一样，断言就抓不住串位。
        let line = completion_metrics_line(11, 22, 33, 44, 55, 66, 77);
        assert!(
            line.starts_with("completion_metrics:"),
            "这一行的形状要与原来一致：{line}"
        );
        for field in [
            "requests=11",
            "flush=22",
            "hold=33",
            "abstain=44",
            "split=55",
            "legacy_complete=66",
            "legacy_incomplete=77",
        ] {
            assert!(
                line.contains(field),
                "这一行必须打出 {field}，否则这个计数器还是只写不读：{line}"
            );
        }
    }
}
