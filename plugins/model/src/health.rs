// SPDX-License-Identifier: GPL-3.0-only
//! 探活只读最近的握手，不向平台发送消息。监听、鉴权、协议和下行均独立报告。
use super::*;
use axum::{Json, Router, extract::State, http::StatusCode, response::Redirect, routing::get};
use serde_json::{Value, json};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use yunxi_contracts::delivery::{DELIVERY_PROTOCOL, deployment_revision};

#[derive(Default)]
struct Evidence {
    authenticated: bool,
    compatible: bool,
    probe: Option<Instant>,
    onebot: Option<(i64, Instant)>,
    marker_error: bool,
}

#[derive(Clone)]
pub(crate) struct Health {
    evidence: Arc<Mutex<Evidence>>,
    pub(crate) revision: Arc<String>,
    headless: bool,
}

impl Health {
    fn new(headless: bool) -> Self {
        Self {
            evidence: Default::default(),
            revision: Arc::new(deployment_revision()),
            headless,
        }
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, Evidence> {
        self.evidence.lock().unwrap_or_else(|p| p.into_inner())
    }
    pub(crate) fn subscribed(&self) {
        self.lock().authenticated = true;
    }
    pub(crate) fn compatible(&self) {
        self.lock().compatible = true;
    }
    pub(crate) fn returned(&self) {
        self.lock().probe = Some(Instant::now());
    }
    pub(crate) fn platform(&self, account: Option<i64>) {
        self.lock().onebot = account.map(|id| (id, Instant::now()));
    }
    pub(crate) fn account(&self) -> Option<i64> {
        self.lock()
            .onebot
            .filter(|(_, t)| t.elapsed() < Duration::from_secs(15))
            .map(|(id, _)| id)
    }
    pub(crate) fn disconnect(&self) {
        let mut ev = self.lock();
        ev.authenticated = false;
        ev.compatible = false;
        ev.probe = None;
    }

    fn status(&self) -> (bool, Value) {
        let ev = self.lock();
        let downlink = ev
            .probe
            .is_some_and(|t| t.elapsed() < Duration::from_secs(25));
        let onebot = ev
            .onebot
            .is_some_and(|(_, t)| t.elapsed() < Duration::from_secs(15));
        let ready = ev.authenticated && ev.compatible && downlink && (self.headless || onebot);
        let ok = ready && !ev.marker_error;
        (
            ready,
            json!({"ok":ok,"mode":if self.headless{"headless"}else{"qq"},
            "revision":self.revision.as_str(),"protocol":DELIVERY_PROTOCOL,"listening":true,
            "authenticated_sse":ev.authenticated,"compatible":ev.compatible,"downlink":downlink,
            "onebot_online":(!self.headless).then_some(onebot),"marker_error":ev.marker_error}),
        )
    }
    pub(crate) fn ready(&self) -> bool {
        self.status().0
    }
}

async fn health(State(state): State<Health>) -> (StatusCode, Json<Value>) {
    let (_, report) = state.status();
    let code = if report["ok"] == true {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (code, Json(report))
}

pub(super) async fn listen(headless: bool) -> std::io::Result<Health> {
    let bind = std::env::var("KOVI_HEALTH_BIND")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_HEALTH_BIND.into());
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    let state = Health::new(headless);
    let app = Router::new()
        .route("/livez", get(|| async { Json(json!({"listening":true})) }))
        .route("/healthz", get(health))
        .route("/", get(|| async { Redirect::temporary("/jarvis/") }))
        // 反向代理应接管 /jarvis/。直访桥接端口时给出明确指引，不能循环跳转。
        .route(
            "/jarvis/",
            get(|| async {
                (
                    StatusCode::NOT_FOUND,
                    "这是 QQ 桥接端口。请访问独立的 yunxi-agent 控制台。",
                )
            }),
        )
        .with_state(state.clone());
    let tracker = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let server = axum::serve(listener, app).into_future();
        tokio::pin!(server);
        let path = ready_file_path();
        loop {
            tokio::select! {
                result=&mut server=>{
                    clear_ready_marker();
                    tracing::error!("探活监听退出: {result:?}");
                    // 监听消失时交由 systemd 拉起，避免无探活的半在线桥继续收发。
                    std::process::exit(1);
                }
                _=tick.tick()=>{
                    let Some(path)=&path else{continue};
                    if tracker.ready(){
                        let matches=std::fs::read_to_string(path).is_ok_and(|s|s.trim()==tracker.revision.as_str());
                        if !matches {
                            let write=write_ready_marker_at(path,&tracker.revision);
                            if let Err(err)=&write && !tracker.lock().marker_error{tracing::error!("就绪标志写入失败: {err}");}
                            tracker.lock().marker_error=write.is_err();
                        }else{tracker.lock().marker_error=false;}
                    }else if path.exists(){clear_ready_marker();}
                }
            }
        }
    });
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn qq_readiness_needs_fresh_platform_and_returned_sse_probe() {
        let h = Health::new(false);
        assert!(!h.ready());
        h.subscribed();
        h.compatible();
        h.platform(Some(123));
        assert!(!h.ready());
        h.returned();
        assert!(h.ready());
        h.platform(None);
        assert!(!h.ready());
        h.platform(Some(123));
        h.lock().probe = Some(Instant::now() - Duration::from_secs(26));
        assert!(!h.ready());
        h.returned();
        h.disconnect();
        assert!(!h.ready());
        h.subscribed();
        h.compatible();
        h.returned();
        h.lock().onebot = Some((123, Instant::now() - Duration::from_secs(16)));
        assert_eq!(h.account(), None);
        assert!(!h.ready());
    }
}
