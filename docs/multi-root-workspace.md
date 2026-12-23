# 多根工作区（Additional Directories）方案

> 状态：历史设计稿。v4.0.0 已移除全工作区快照、`validate`、`rollback`、`branch`/`fork` 与 `worker`/`orchestrate`，文中相关章节仅作存档；多根读写与自身 `edit` 哈希校验仍可按此推进。
> 背景：`acp-08` 的跨仓库任务里，`../mygo` 的 read/edit/write 全部报 `INVALID_PATH`，模型只能改用 `exec` + Python 修改外部仓库，绕过快照、rollback 和乐观锁。
> 目标读者：SourceHarness 内核、ACP 传输层、MyBuddy 外部 Agent 接线。

---

## 一、问题与目标

当前 `WorkspaceContext` 只有一个 `root`：

- 相对路径都相对 `cwd`；
- `read` 允许工作区外绝对路径的**只读**访问（目录只做 1 层浅列举）；
- `edit` / `write` 严格限制在 `root` 内；
- `save_workspace` / `walk_capture` / `manifest` / `rollback` 都只针对 `root`。

这对单仓库任务是对的，但 MyBuddy 的跨仓库任务（外壳仓库 + `../mygo`）会强迫模型走 `exec` 改外部文件，导致：

- 外部修改没有快照，`rollback` 不可用；
- 外部修改没有 revision 冲突检测；
- 5 次 `INVALID_PATH` 浪费轮次；
- 错误文案没有告诉模型“外部读用绝对路径、外部写需要 additional root”。

目标：

1. 每个 ACP session 有 **一个主根（cwd）** 和 **0..N 个附加根**；
2. 相对路径语义不变（始终相对主根）；
3. 附加根可读；P2 起可写，并纳入快照/rollback；
4. 不破坏旧 session 的 journal/manifest 兼容性；
5. 安全边界显式、可审计：没有声明过的路径仍然不能写。

非目标：

- 不做任意路径白名单/沙箱；`exec` 仍然不是 OS 沙箱。
- 不做嵌套根（`root` 包含 `additional` 或反之）的自动合并；直接拒绝。
- 不在 P1 改 `edit/write` 的跨根语义；P1 只读。

---

## 二、ACP 契约

ACP v1 的 `session/new` 与 `session/resume` 已定义：

```jsonc
{
  "cwd": "C:\\repo\\dsh-desktop-shell",
  "mcpServers": [],
  "additionalDirectories": ["C:\\repo\\mygo"]
}
```

语义：

- `cwd` 仍是相对路径的基准；
- `additionalDirectories` 是扩展的文件系统范围；
- `session/resume` 的列表是“本次会话完整结果列表”，允许与首次不同，但本方案建议**要求一致**，避免 manifest 键漂移；
- 目录必须是绝对路径、存在、是目录；不允许 `..`、glob、空串。

MyBuddy 现状：

- `ExternalAgentPromptRequest.additionalDirectories?: string[]` 已存在；
- `ExternalAgentRuntime` 会把它放进 `sessionRequest`；
- 但 renderer 的 `sendMessage` 没有传，任务模型也没有持久化字段；
- 因此需要 MyBuddy 侧补一个任务级字段 + 选择器，并在续聊时复用同一个列表。

---

## 三、数据模型

```rust
pub struct WorkspaceRoot {
    /// Canonical absolute path.
    pub path: PathBuf,
    /// Stable, unique label used in manifest keys and diagnostics.
    pub label: String,
    /// P1: false for additional roots; P2: true.
    pub writable: bool,
}

pub struct WorkspaceConfig {
    pub root: PathBuf,                    // primary (cwd)
    pub additional_roots: Vec<PathBuf>,   // canonicalized by WorkspaceContext::new
    pub max_file_bytes: usize,
    pub max_list_entries: usize,
}

pub struct WorkspaceContext {
    primary: WorkspaceRoot,
    additional: Vec<WorkspaceRoot>,
    config: WorkspaceConfig,
    snapshots_disabled: Arc<AtomicBool>,
}
```

规则：

- 所有根都 `canonicalize_clean`；存在、是目录；
- 主根与附加根之间不允许相等或互相包含（`starts_with` 双向检查）；
- 附加根之间不允许相等或互相包含；
- label 取目录 basename，清洗为非保留字符；冲突追加 `-2`、`-3`；
- 旧 API 保留：
  - `root()` 返回主根；
  - `relative_display(canon)` 对主根保持现状；
  - 新增 `roots()`、`root_label(canon)`、`display_path(canon)`、`resolve_absolute(path, mode)`。

`WorkspaceContext::new` 保持单根行为；新增：

```rust
pub fn with_roots(config: WorkspaceConfig) -> Result<Self, String>
```

`Session::open_with_mcp` 增加 roots 参数（或用 `Options` 承载），`open` 传空；ACP `session/new|resume` 传解析后的列表。

---

## 四、路径解析

### 4.1 相对路径

始终相对主根，语义不变：

```text
read("README.md")        -> <primary>/README.md
edit("app.go")           -> <primary>/app.go
```

包含 `..` 的相对路径：

1. 先 `primary.join(path)` 并 canonicalize；
2. 若落在主根内，规范化为主根相对路径；
3. 若落在附加根内，规范化为该根相对路径（P1 只读，P2 可写）；
4. 否则返回 `EXTERNAL_READ_REQUIRES_ABSOLUTE`（read）或 `OUTSIDE_WORKSPACE`（edit/write）。

### 4.2 绝对路径

- canonicalize；
- 若落在主根：等价于主根相对路径，`display` 用相对形式；
- 若落在某个附加根：`display` 用绝对路径（模型可直接复用），manifest 键用 `@label/rel`；
- 若落在所有声明根之外：
  - read：保持现有“外部绝对路径只读”行为，目录 1 层浅列举；
  - edit/write：`OUTSIDE_WORKSPACE`，提示“用 exec，或在 additionalDirectories 中声明”。

### 4.3 展示与回传

- 主根：保持 `ctx.relative_display` 的相对形式；
- 附加根：工具结果里展示绝对路径，避免模型猜测 `@label` 语法；
- 内部 manifest 键：`@label/rel`，例如 `@mygo/internal/platform/platform.go`；
- 日志/诊断：同时带 label 和绝对路径。

---

## 五、工具行为矩阵

| 工具 | 主根 | 附加根（P1） | 附加根（P2） | 声明外绝对路径 |
|---|---|---|---|---|
| `read` | 相对/绝对 | 绝对只读；目录可全量列举（按该根 ignore） | 同 P1 | 只读；目录 1 层浅列举 |
| `read(pattern)` | 支持 | 绝对根内搜索 | 同 P1 | 不支持（提示绝对文件或声明根） |
| `edit` | 相对/绝对 | `ADDITIONAL_ROOT_READ_ONLY` | 绝对路径可写 | `OUTSIDE_WORKSPACE` |
| `write` | 相对/绝对 | 同上 | 绝对路径可写 | 同上 |
| `exec` | cwd=主根 | 可用绝对路径访问 | 同 P1 | 不受限（既定非沙箱语义） |
| `validate` | 主根 cwd | 只读输入 | 快照包含可写附加根 | 不适用 |
| `rollback` | 主根键 | 无快照 | 按 `@label/rel` 恢复所有根 | 不适用 |
| `branch/fork` | 主根 | 复制/引用附加根（P3 决定） | 同上 | 不适用 |
| `worker spawn/merge` | 主根 | P3 再定；默认只复制主根 | 同上 | 不适用 |

> P1 的“附加根只读”是有意的：先把路径解析、搜索、错误文案跑通；写路径和快照一起在 P2 落地，避免出现“能写但 rollback 不覆盖”的半成品。

---

## 六、快照与 rollback

### 6.1 目录遍历

新增：

```rust
fn walk_roots(ctx: &WorkspaceContext, limit: usize)
    -> Result<(Vec<(String, PathBuf)>, bool), String>
```

- 主根先遍历，附加根按声明顺序；
- 每个根使用自己的 `Ignore::read(root)`；
- `max_list_entries` 是**所有根合计**上限；超限时 `all=false`；
- 返回 `(label, absolute_path)`，避免后续 `strip_prefix` 歧义。

### 6.2 manifest 键

旧格式（单根，无前缀）：

```json
{"README.md": "<hash>", "src/main.rs": "<hash>"}
```

新格式：

```json
{
  "README.md": "<hash>",
  "@mygo/internal/platform/platform.go": "<hash>"
}
```

- 主根键保持旧格式，保证旧 session 的 manifest 仍能 rollback；
- 附加根键统一 `@label/` 前缀；
- `permitted` 只校验 `/` 后的相对部分；
- `metadata_revision` 的 name 参数使用完整键，避免同名文件哈希碰撞。

### 6.3 快照调用点

`save_workspace` / `save_workspace_best_effort` / `workspace_version` / `snapshot_manifest` 都改用 `walk_roots`：

- `manifest` 循环 `(key, path)`；
- `verified_dirs` 按根维护；
- `copy_workspace` 的复制目标按 `@label/rel` 建子目录；
- `rollback` 的 `load_manifest` 返回键；恢复时按 `@label` 解析到根；
- `changed_since_checkpoint` / `changes_since_start` 的展示保持键名（主根旧键、附加根 `@label`）。

### 6.4 exec

`exec` 的 cwd 仍是主根；`before_workspace_revision` / `workspace_revision` 覆盖所有根：

- 附加根内的改动也会出现在 `changed` 列表；
- `changed` 的展示用 `@label/rel`；
- 只读命令跳过所有根的快照（现状语义不变）。

### 6.5 rollback

- `to_event` / 最新 checkpoint 的 manifest 同时包含主根和附加根；
- 路径过滤参数支持：
  - 主根相对路径（旧语法）；
  - 绝对路径（匹配附加根）；
  - `@label/rel`（内部/测试用）；
- 恢复时对每个根做 `canonicalize` + `permitted` + 父目录校验；
- 附加根被移出声明列表时，rollback 报 `ROOT_UNAVAILABLE`，不猜测。

### 6.6 兼容性

- 旧 manifest（无 `@` 键）按主根解析；
- 新 manifest 被旧二进制读取不在支持范围（回滚版本需同时回滚数据）；
- session meta 增加 `roots.json`（canonical paths + labels + writable），resume 时校验列表一致；
- 若 `session/resume` 的 additionalDirectories 与 roots.json 不一致：返回 `-32602`，要求新建 session；不在旧 journal 上原地换根。

---

## 七、ACP 与 MyBuddy 接线

### 7.1 SourceHarness

`session/new`：

1. 解析 `additionalDirectories`（字符串数组）；
2. 每个路径必须绝对、存在、目录；
3. 调 `WorkspaceContext::with_roots`；
4. 把 roots 写入 session meta；
5. 返回 `sessionId`。

`session/resume`：

1. 读取 session meta 的 roots；
2. 请求里的列表必须与 meta 完全一致（顺序可不同，集合必须相同）；
3. 不一致返回 `-32602`，提示新建 session；
4. 一致则 `Session::open_with_mcp` 带 roots。

`initialize` 的 `agentCapabilities` 不需要新增字段；`additionalDirectories` 是 ACP baseline 的可选行为，按客户端是否发送处理。

### 7.2 MyBuddy

任务模型新增：

```ts
additionalDirectories?: string[];
```

- 任务创建/设置页增加目录选择器（至少一个“附加工作区”入口）；
- `ExternalAgentPromptRequest` 传递该字段（runtime 已支持）；
- 任务持久化 `additional_directories_json`；
- 续聊时原样复用；
- 选择器需阻止主 cwd 的嵌套/重复目录；
- UI 明示：附加根在 P1 只读；P2 起可写。

### 7.3 迁移

- 旧任务没有该字段 → `[]`，行为不变；
- 旧 ACP session 没有 roots.json → 按单根 resume；不接受新的 additionalDirectories；
- MyBuddy 侧先隐藏入口，等 SourceHarness P2 可写后再开放。

---

## 八、分阶段实施

### P1：只读附加根 + 路径提示（小）

1. `WorkspaceConfig.additional_roots` / `WorkspaceContext::with_roots`；
2. ACP `session/new|resume` 解析并校验 `additionalDirectories`；
3. `read` 对附加根内绝对路径按工作区文件读取；目录按该根 ignore 全量列举；
4. `edit/write` 对附加根返回 `ADDITIONAL_ROOT_READ_ONLY`；
5. 移除当前的 `../` 误报：`EXTERNAL_READ_REQUIRES_ABSOLUTE` / `OUTSIDE_WORKSPACE` 文案；
6. 测试：root 解析、重叠拒绝、只读 edit 拒绝、ACP E2E。

### P2：可写附加根 + 快照（核心）

1. `walk_roots` / manifest `@label` 键；
2. `edit/write` 绝对路径解析到附加根；
3. exec 快照覆盖所有根；
4. rollback 按 `@label` 恢复；
5. 测试：跨根 edit → exec → rollback；附加根文件冲突；旧 manifest 兼容。

### P3：MyBuddy UI 与多根生命周期

1. 任务字段 + 选择器 + 持久化；
2. 续聊 roots 一致性校验；
3. `branch/fork/worker` 对附加根的复制/共享策略；
4. 权限策略（哪些根可写、是否允许删除）。

---

## 九、测试清单

- `WorkspaceContext::with_roots`：绝对化、去重、重叠拒绝、label 冲突。
- 路径矩阵：主根相对、附加根绝对、`..` 规范化、声明外绝对、symlink 逃逸。
- `read`：附加根文件、目录、ignore、max_list_entries 合计。
- `edit/write`：主根正常、附加根 P1 拒绝 / P2 可写、声明外拒绝。
- 快照：主根 + 附加根 manifest、exec 改动、rollback 恢复、旧格式兼容。
- ACP E2E：session/new 带 additionalDirectories → prompt 读/写 → resume 一致 → rollback。
- 安全：附加根内 symlink 指向声明外 → 拒绝；root 被删除 → `ROOT_UNAVAILABLE`。

---

## 十、风险与取舍

- **快照键迁移**：旧 manifest 无前缀，新键有 `@label`；必须双读、单写，避免旧 session rollback 失效。
- **缓存前缀**：manifest 键不直接进 prompt，但工具输出展示会从相对路径变成绝对路径；同一 session 内保持一致即可。
- **branch/worker**：多根会放大复制和合并成本；P2 先只保证主 session 的 rollback，branch/worker 放 P3。
- **exec 非沙箱**：声明根不改变 exec 的权限边界；安全说明必须写清楚。
- **ACP 语义**：`session/resume` 的 additionalDirectories 允许变化，但本方案为了 manifest 稳定要求集合一致；这是有意的严格化，需在文档/错误里说明。
