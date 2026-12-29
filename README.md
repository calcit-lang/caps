# caps

`caps` is the package manager and immutable module-store manager for Calcit projects.
It resolves `deps.cirru`, Git/SemVer references and transitive dependencies, then
materializes verified revisions and installs a project-local `.calcit/modules/` view.
It is a production tool, not a compiler subcommand or workflow template. Calcit core
owns language/runtime and module-loading semantics; `calcit-native-ffi` owns native ABI
constants and raw types.

`caps` is maintained independently from the Calcit compiler. The three versions have
separate ownership:

- `caps --version` reports the package-manager version;
- `deps.cirru :calcit-version` declares the project toolchain;
- `caps verify --toolchain` probes the installed `calcit` and checks
  `@calcit/procs` against that declaration.

Use `--calcit-version <version>` only when CI or an embedding environment has already
verified a toolchain that is not discoverable through `PATH`.

```bash
cargo install calcit-caps
caps
caps tree
caps tree --workspace workspace.cirru
scripts/github_workspace_evidence.py --workspace workspace.cirru --output remote-evidence.cirru
caps tree --workspace workspace.cirru --remote-evidence remote-evidence.cirru
caps why calcit-lang/calcit.std
caps status
caps outdated --toolchain
caps outdated --toolchain --format edn
caps verify --toolchain
caps verify --target wasm
caps verify --world realtime
caps --override Respo/respo-ui.calcit=../respo-ui.calcit
caps --override Respo/respo-ui.calcit=../respo-ui.calcit tree
caps --override Respo/respo-ui.calcit=../respo-ui.calcit verify --toolchain
caps reset
caps --strict --locked
caps --strict-exact
caps upgrade calcit-lang/calcit.web@0.5.2
caps upgrade --dry-run calcit-lang/calcit.web@0.5.2
caps upgrade --all
caps upgrade --lock
```

多仓库升级可复用现有 `tree` 命令生成离线、只读的依赖顺序计划。默认输出 Cirru EDN；
inventory schema、分类和 blocker 语义见 [Workspace 升级计划](docs/workspace-upgrade-plan.md)。

The default manifest is `deps.cirru` in the current directory. Every command also
accepts an explicit manifest path as the positional input.

## 中文

`caps` 是 Calcit 项目的包管理器与不可变模块存储管理器。它负责解析
`deps.cirru`、Git/SemVer 引用和递归依赖，并把校验后的 revision 安装成项目本地的
`.calcit/modules/` view。

它是生产包管理工具，不是编译器子命令或 workflow 模板。Calcit core 负责语言、
运行时与模块加载语义；`calcit-native-ffi` 负责 native ABI 常量与底层类型。

`caps` 与 Calcit 编译器独立维护。`caps` 包版本、项目声明的 `:calcit-version`、PATH
中的真实 Calcit toolchain 各自独立；`caps verify --toolchain` 会对它们以及
`@calcit/procs` 做一致性守门。仅在 CI/嵌入环境已自行验证 toolchain 时使用
`--calcit-version <version>` 覆盖探测结果。

稳定边界、恢复语义与迁移矩阵见 [extraction contract](docs/extraction-contract.md)。

### 消费者验收的本地候选覆盖（`--override`）

类库发版前需要用真实消费者验收本地未发布候选时，可在消费者项目中通过可重复选项
`--override <owner/repo>=<local-path>` 建立隔离的项目本地模块视图，无需手工拼装
`.calcit/modules/` symlink 或改写消费者 `deps.cirru`：

```bash
# 在消费者仓库中以本地候选安装并审计视图（不修改 deps.cirru 与全局 module-caches）
caps --override Respo/respo-ui.calcit=../respo-ui.calcit
caps --override Respo/respo-ui.calcit=../respo-ui.calcit tree
caps --override Respo/respo-ui.calcit=../respo-ui.calcit why Respo/respo-ui.calcit
caps --override Respo/respo-ui.calcit=../respo-ui.calcit status
caps --override Respo/respo-ui.calcit=../respo-ui.calcit verify --toolchain

# 验收结束后恢复原发布图
caps reset
```

- **诚实来源与审计**：`tree`、`why`、`status`、`verify` 与 `.calcit/caps-state.cirru`
  明确标注 `:local-candidate`、原声明 ref（`replaces <ref>`）、本地路径、Git commit 与
  `clean`/`dirty` 状态，不伪装成远端 tag 或不可变 store receipt。
- **保留依赖与工具链检查**：递归依赖仍执行完整冲突检查，不能通过 overlay 静默屏蔽不
  可比较的 ref 冲突；`verify --toolchain` 与 `--target`/`--world` 检查保持不变。
- **隔离与默认拒绝**：仅写入当前项目的 `.calcit/` 视图（含本地候选的 native
  realization），不修改共享 `~/.config/calcit/module-caches/`、消费者源码或 `deps.cirru`；
  `--strict` 与未传 `--override` 的 `status`/`verify` 默认拒绝本地候选视图；`add`、
  `remove`、`outdated`、`upgrade`、`version`、`download`、`clean` 与 `tree --workspace`
  均拒绝 `--override`。

### 锁文件（`caps.lock.cirru`）、SemVer `--strict` 与一键升级

- **渐进兼容锁文件（Schema v1）**：常规安装（非 `--override` 且非 `--locked`）会在
  `deps.cirru` 同级生成或幂等更新确定性字典序的 `caps.lock.cirru`，记录每个模块的
  `:repository`、`:reference`、`:ref-kind`、不可变 40 位 `:commit` SHA 与递归
  `:dependencies`。无锁文件的存量项目保持零报错兼容。
- **防篡改与离线缓存加速**：存在 `caps.lock.cirru` 时，若本地 `~/.config/calcit/module-caches/`
  已命中锁定的不可变 `<commit>`，直接复用本地缓存而跳过冗余 `git ls-remote`；若本地未命中，
  拉取远端时会核对 commit SHA，拦截 tag 被静默重打并提示 `caps upgrade <pkg>` 或
  `caps upgrade --lock`。CI 可使用 `--locked` 强制要求锁文件存在且与 `deps.cirru` 完全一致。
- **SemVer 兼容的 `--strict` 裁决**：`--strict` 允许满足标准 SemVer 兼容性的传递版本提升
  （`>=1.0.0` 同 major、`0.y.z (y > 0)` 同 `0.y`，以及在根 `deps.cirru` 或 `caps.lock.cirru`
  中显式裁决的 `0.0.z`），同时仍拒绝跨破坏性版本分叉、branch 引用与本地候选。需要零版本提升
  检查时可使用 `--strict-exact`。
- **一键升级与定向版本升级**：`caps upgrade <org/repo>@<ref>` 可将已有直接依赖（含
  `:dev-dependencies`）定向更新到指定 tag/branch/commit，并同步刷新 `caps.lock.cirru`
  与 `.calcit/modules/`（远端解析失败时不会改写 `deps.cirru`）；`caps upgrade <org/repo>`
  升级到最新 SemVer tag；`caps upgrade --dry-run ...` 仅预览变更而不修改文件；
  `caps upgrade --all` 并发升级全部 `:dependencies` / `:dev-dependencies`、同步
  `:calcit-version` 与 `@calcit/procs`，并刷新 `caps.lock.cirru` 与 `.calcit/modules/`；
  `caps upgrade --lock` 在不修改 `deps.cirru` 的前提下刷新传递依赖与 `caps.lock.cirru`。

## Compatibility and releases / 兼容与发布

- caps has its own SemVer cadence and does not release in lockstep with Calcit;
- the project toolchain remains the exact `deps.cirru :calcit-version`;
- module store/project-view paths and recovery behavior follow the frozen extraction
  contract;
- native verification consumes ABI v1 from `calcit_native_ffi 0.1.3` with default
  features disabled;
- production releases are created from verified `main`; the release workflow publishes
  both the crate and an Ubuntu Linux x64 binary with a checksum manifest.

The selected `setup-calcit` consumer binary `0.1.1` has been verified with both Calcit `0.14.3`
and Calcit `0.32.1` (Linux CI paths exercised by Calcit Workflow and `calcit.std 0.2.47`).
`caps 0.1.2` is the latest published patch release on GitHub Releases and crates.io.
Any release selected by `setup-calcit` must include both `caps` and
`caps-release-manifest.json` on its GitHub Release before consumer cutover.

| caps release | `deps.cirru :calcit-version` | `@calcit/procs` | Native modules | Support status / 支持状态 |
| --- | --- | --- | --- | --- |
| `0.1.1` | exact `0.32.1` | exact `0.32.1` when present | C-safe ABI v1, verified with `calcit_native_ffi 0.1.3` and default features disabled | Verified on Linux CI (Calcit Workflow with `setup-calcit v1.5.0` and `calcit.std 0.2.47`; strict/toolchain, native/JS, and timer lifecycle gates passed; bounded to executed Linux CI paths, not blanket cross-platform or future-version coverage) / Linux CI 已实测通过（Calcit Workflow 搭配 `setup-calcit v1.5.0` 与 `calcit.std 0.2.47`，严格类型/toolchain、native/JS 与 timer 生命周期门禁均通过；仅覆盖已执行的 Linux CI 路径，不代表全平台或未来版本无条件兼容） |
| `0.1.1` | exact `0.14.3` | exact `0.14.3` when present | C-safe ABI v1, verified with `calcit_native_ffi 0.1.3` and default features disabled | Published stable; GitHub binary and manifest plus cross-project setup smoke verified / 稳定版已发布；GitHub 二进制、manifest 与跨项目 setup smoke 已验证 |
| `0.1.0` | exact `0.13.72` | exact `0.13.72` when present | C-safe ABI v1, verified with `calcit_native_ffi 0.1.3` and default features disabled | Published stable; isolated crates.io install and fresh-store Calcium native/toolchain smoke passed / 稳定版已发布；隔离安装与 Calcium native/toolchain smoke 通过 |
| `0.1.0-rc.2` | exact `0.13.72` | exact `0.13.72` when present | C-safe ABI v1, verified with `calcit_native_ffi 0.1.3` and default features disabled | Published candidate; Calcium Workflow and Respo install/tree/status/verify smoke passed / 候选已发布，真实项目 smoke 已通过 |

`caps` can parse other exact Calcit SemVer declarations, but they are not a supported
release combination until added to this table after cross-project smoke. The installed
`calcit` and `@calcit/procs`, when present, must exactly match the declared project
toolchain; each target platform still requires its own native verification.

Migration and core cutover are tracked by
[calcit#546](https://github.com/calcit-lang/calcit/issues/546) and
[calcit#554](https://github.com/calcit-lang/calcit/issues/554), with core cutover in
[calcit#555](https://github.com/calcit-lang/calcit/issues/555). Shared ABI consumer
tracking is in
[calcit-native-ffi#9](https://github.com/calcit-lang/calcit-native-ffi/issues/9).

`caps` 独立采用 SemVer，不与 Calcit 锁步发布；项目 toolchain 仍由
`deps.cirru :calcit-version` 精确声明。store/view 路径、恢复语义和 native ABI v1
兼容边界遵循 extraction contract。native verifier 直接使用关闭默认 features 的
`calcit_native_ffi 0.1.3`；生产版本只从验证通过的 `main` 发布，同时包含 crate，以及供
`setup-calcit` 直接下载并校验的 Ubuntu Linux x64 二进制。
`setup-calcit` 已实测使用 `caps 0.1.1` 搭配 Calcit/`@calcit/procs` `0.14.3` 与
`0.32.1`（Linux CI 路径）；`0.1.2` 为当前最新发布的 patch 版本。启用消费端切换前，
对应 GitHub Release 必须同时包含 `caps` 和 `caps-release-manifest.json`。
其他 Calcit SemVer 虽可被解析，但只有经过跨项目 smoke 并加入上表后才构成正式支持
组合，且不同目标平台仍需各自的 native 实测。候选发布与 core cutover 由上述 Issues 追踪。

Release evidence / 发布验证：从 crates.io 安装 `calcit-caps 0.1.0-rc.2` 后，
Calcium Workflow 在 fresh store 上通过 `caps --ci`、`tree`、`status`、
`verify --toolchain` 与 Calcit check，其中 `calcit-wss` 和 `calcit.std` 的 native
realization/receipt 均通过；Respo 通过同组 caps smoke 与 27/27 tests。`0.1.0`
由这份已验证实现直接提升，并已从 crates.io 隔离安装；在 fresh HOME/store 的 Calcium
Workflow 中再次通过 16 modules install/tree/status/verify、`calcit-wss` 与 `calcit.std`
native realization/receipt、Calcit/`@calcit/procs` 0.13.72 toolchain guard 以及 Calcit check-only。

## Development / 开发

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

Issue 与 PR 的标题、正文和阶段性进度保持中英双语。生产功能通过 PR 合并；发布版本
从已验证的 `main` 打不带 `v` 前缀的 tag。
