# AutoBiubiu 仓库指南

AutoBiubiu 是 Windows 10/11 上的 biubiu 活动助手。Svelte 5 + TypeScript 负责界面，Tauri 2 + Rust 负责客户端连接、活动进度、任务计时、领奖和本地记录。界面、日志与项目文档使用简体中文。

## 按任务找入口

前端从 `src/main.ts` 挂载 `src/App.svelte`。下表的 Rust 文件均位于 `src-tauri/src/`。

| 要改的行为 | 先看这里 |
| --- | --- |
| 活动选择、筛选、详情和样式 | `src/App.svelte`、`src/lib/workspace.ts`、`src/lib/ActivityCard.svelte`、`src/app.css` |
| 操作参数、状态快照 | `src/lib/types.ts` 的 `DispatchRequest` 和 `Snapshot` → `src/lib/ipc.ts` → `lib.rs` → `Engine::dispatch` 或 `Engine::snapshot`。见[架构说明](docs/architecture.md) |
| 任务识别、游戏匹配、分组与计时 | `domain.rs` 的 `simplify_activity`、`task_requirement`、`build_plan`、`valid_interval` |
| 执行顺序、停止、领取和抽奖 | `engine.rs` 的 `prepare_execute` → `execute_pending` → `execute_group` → `accelerate`。见[活动与任务执行](docs/activity.md) |
| 客户端识别、连接与活动请求 | `client_platform.rs`、`client_settings.rs`、`backend.rs`。见[客户端协议](docs/protocol.md) |
| 会员、免费游戏资格与时长趋势 | `membership.rs`、`entitlement.rs`、`engine.rs` 的 `durationHistory`、`src/lib/durationTrend.ts` |
| 窗口、托盘、退出与更新 | `lib.rs`、`src-tauri/tauri.conf.json`、`updates.rs` |
| 数据目录、旧数据迁移与持久化 | `lib.rs`、`storage.rs`、`engine.rs` 的 `restore_run`。见[数据文件说明](docs/data.md) |

## 修改时保留的行为

- 前端业务操作沿用 `dispatch({ action, payload })`，修改时同步前端类型、调用点和 Rust 分支。新增独立 Tauri 命令时才需要在 `lib.rs` 注册。界面每 2 秒通过 `get_state` 读取本地快照，轮询应保留用户的选择和编辑草稿。
- 公开导入和公开刷新只读活动规则。执行前按所选活动刷新账号进度，保留任务 ID 的数字或字符串类型。依据服务端当日状态判断完成情况，历史 `finishCount` 仅用于核对变化。
- `type: 7` 加速任务按平台、游戏、区服合并，组内取最长时长。只累计客户端确认匹配的有效区间。手机端任务在自动匹配、手动映射和领取时都要排除。
- `autoClickTasks` 是本轮启动选项，默认关闭。已有抽奖次数可在加速前使用。有奖点击任务（`type: 9`）仅在确认加速后处理，每轮按活动和任务去重。仅跳转的 `type: 12` 跳过。
- 领取与抽奖复用 `collect`、`draw_tickets` 和 `mutation`。发请求前持久化 `run.pending`，结果不明时保留标记并暂停，禁止自动重发。停止请求独立于操作锁，清理加速时只处理 `ownedGameId` 记录的游戏。
- 运行数据默认在 EXE 旁的 `data/`，debug 和 release 各有一份。变更存储格式时检查旧记录恢复，保留待核对状态。会话凭据仅驻留 Rust 内存，快照、日志和测试样本均须脱敏。

## 开发与验证

在仓库根目录执行命令。开发环境需要 Node.js 22.12+、Rust 1.85+（MSVC）、Visual Studio C++ 构建工具、Windows SDK 和 WebView2。首次安装依赖用 `npm ci`。

- `npm start` 启动完整桌面开发版。`npm run dev` 仅预览界面，浏览器没有 Tauri IPC。`Start-AutoBiubiu.cmd` 优先启动已有 EXE，验证源码修改时注意构建时间。
- 前端改动运行 `npm run build`（含类型检查，输出到 `build/`）和 `npm run test:frontend`。仅检查类型用 `npm run check`。前端用例在 `test/frontend.test.ts`。
- Rust 改动运行 `npm run test:rust`。测试在各模块内，队列场景可复用 `engine.rs` 的 `MockService`。只跑任务引擎用例可用 `npm run test:rust -- engine::tests`。
- `npm test` 覆盖前端、Rust、便携包与发布脚本。桌面交互和 PowerShell 辅助脚本另行验证，详见[开发者说明](docs/development.md)。

验证桌面交互时，先确认没有其他 AutoBiubiu 实例，再构建并指定本次的 EXE。下列命令使用默认 Cargo 输出目录。

```powershell
node scripts/tauri.mjs build --debug --no-bundle
node scripts/smoke-desktop.js src-tauri/target/debug/AutoBiubiu.exe
```

冒烟测试使用隔离数据和真实桌面 IPC，模拟活动与关机状态，报告和截图位于 `data/tauri-smoke-*/`。`npm run test:desktop` 默认使用 release EXE。

## 版本与打包

- 版本号以 `package.json` 为准。`npm run version:sync` 会同步 `package-lock.json`、`src-tauri/tauri.conf.json`、`src-tauri/Cargo.toml` 和 `src-tauri/Cargo.lock`。`npm test` 和 `npm run build` 也会触发同步，提交前核对差异。
- `npm run pack` 构建 release EXE，`npm run dist` 额外生成便携 ZIP。两者成功后都会清理 debug 和 release 下的本体中间产物与过期第三方构建缓存，保留最新的第三方依赖中间件以加速后续编译。推送到 `main` 会触发[自动发布工作流](.github/workflows/release.yml)的版本检查。
