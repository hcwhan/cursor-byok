# 工程指南

**目录结构即架构。** 从最小的端到端行为开始。让职责留在所属层级；删除过时路径，避免添加兼容层或推测性抽象。引入新库或重新实现某项能力前，先检查现有依赖。

## 仓库来源与功能删除范围

- 本项目 fork 自 https://github.com/zkldwxz/cursor-byok。
- 当前对齐 commit：`c4d3a67ba60535aa5eb4ed5b8043e06baadb6a83`。
- 已删除与模型 BYOK 无关的功能:
  - Magpie 供应商（含 GenerateImage 图像生成）
  - Antigravity 供应商（ACP 通道、原生 Agent、BYOK ↔ ACP 交接与 MCP 桥）
  - Google AI Ultra 供应商（Pi 通道、托管安装、隔离登录、RPC 与工具桥）
  - 软件更新（更新提示与设置、检查/下载/安装/替换、便携更新、Tauri updater 配置、更新签名及产物）
  - 外部 API（OpenAI/Anthropic 兼容推理入口、独立推理监听、API 密钥设置与 Docker 镜像）
  - 旧版配置导入（旧版 YAML 配置读取、模型预览、导入与入口）
  - 浏览器 DevTools（浏览器扩展、浏览器工具与桥接、原生消息注册、设置卡片及打包发布）
  - Ago Lite 浏览器扩展推荐文档
  - 手机遥控（手机 App、浏览器遥控端、配对/中继/手机会话、桌面设备管理、Android 构建与 iroh 中继；保留 SSH 推理反向代理与 `remote-proxy`，共享库改为 `proxy-tunnel` 且只直连）
  - 代码检索优化与工作区扩展（代码检索优化开关、SemanticSearch 工具与索引/模型缓存、`semble-core`、`semantic-mcp`、BYOK Workspace Symbols 扩展及安装分发）
  - 通用插件系统（插件页、运行时、SDK、Worker、安装、OAuth、资源导入导出、模型接入与管理 API；保留 Cursor 自有插件接口）
  - 极简模式（内部 Minimal 提示模式、极简提示词与运行时、`Shell.minimal` 工具变体、设置 API 与快照状态、桌面开关与命令；保留 `local_run`、Shell 工具与常规 Agent 模式）
  - 缓存补热（空闲后自动重放模型请求、设置与快照状态、桌面开关、演示接口与文案；保留普通缓存读取用量统计、常规重试与超时）
  - 设备迁移（模型配置单文件的导出与导入、管理 API 与设置卡片，以及仅服务导出的桌面外部 URL 打开通道与 Tauri opener 依赖；保留已导入模型与 SQL 数据库迁移）
  - 故障演练（故障注入引擎与内存规则、`/provider/faults*` 管理 API、模型页演练面板与入口、态势快照演练状态与字段、命令面板告警与清除命令、演示、测试与文案；保留普通模型连通性测试、快照与命令面板其它能力）
  - 供应商预设（模型页预设面板与入口、`/provider/presets*` 管理 API、态势快照 `presets` 字段、命令面板激活预设命令、演示预设与本地列表存储、专属测试与三语文案；保留模型编辑弹窗的「常用预设」端点快捷填充、模型拖拽排序与已生效的模型顺序）
  - 详细模式与诊断包导出（调用观测开关、完整请求与响应原文、逐块耗时、Cursor 追踪采集与工件、调用详情预览、`/conversations/{id}/diagnostic-pack` 与桌面导出入口、快照 `gates` 与 `service.trace_dropped_events`、相关 API/类型/演示/基准/测试/文案；保留调用事实与 Token 构成、用量、阶段耗时、火焰图阶段时间轴与指标、会话成本面板与 `/conversations/{id}/cost`、常驻官方调用摘要）
  - 产品演示（独立浏览器演示控制台、内存模拟管理 API、演示数据与诊断夹具、演示入口、演示构建配置和 `build:demo` 脚本、演示用模拟 macOS 窗控装饰与平台预覆写、仅服务演示构建的 TypeScript 配置通配、专属测试与文案；保留正式 Tauri 桌面控制台、服务端与真实管理 API、共享组件/API 类型、真实平台检测与主题/快捷键 data-platform 属性、Vite 与 i18n 构建插件和共享语言/主题存储）
- 其它删除功能请逐项登记

## 仓库结构

```text
.
├── apps/                   应用与工作区工具
│   ├── desktop/            React 控制台与 Tauri 桌面壳
│   └── remote-proxy/       远程工作区 HTTP 代理
├── crates/                 共享 Rust 库
│   └── proxy-tunnel/       推理代理的直连 QUIC 隧道
├── server/                 Cursor 后端、供应商、管理 API 与 SQLite 存储
├── protocols/cursor/       源 protobuf 定义
├── support/                协议工具与基准测试
├── docs/                   运维指南与发布说明
├── images/                 项目文档图片
├── .agents/skills/         各领域贡献者说明
└── .github/                CI、发布工作流与仓库门禁
```

## 开发与验证

命令与启动方式见[本地开发](README.md#本地开发)及 [Makefile](Makefile)，此处不重复列出。全量检查集中在 git commit 前执行一次。

| 场景 | 验证范围 |
| --- | --- |
| 日常改动 | 按影响范围运行相关的测试、类型检查和格式化检查 |
| 纯文档改动 | 运行 `make check-repo` |
| git commit 前 | 运行一次 `make check` |

- **[仓库门禁](.github/scripts/)**：检查模块头注释、SQL 投影、迁移、依赖、工具资源、版本与文档。
- **[CI](.github/workflows/ci.yml)**：还检查各平台构建与 lint、生成的 locale 文件以及依赖安全通告。

- **行为变更**：先写以用户可见规则命名的失败测试，再修复并与测试一起交付；适用时覆盖缺失依赖、部分失败、并发与重启恢复。
- **存储变更**：在真实数据库副本上测量改动前后的行数和文件大小。
- **不相关的失败**：单独报告，不顺带修复。

## 代码与沟通

- Rust 模块以一行 `//!` 说明职责开头。注释解释原因；server 目录下的注释使用英文。错误信息要指明失败的对象与约束。相同逻辑出现第二次副本后再抽取为公共逻辑。
- 存储结构变更时，只迁移一次，并只读取新结构。保持组件模块化；跨层移动行为前需说明新的边界。
- 前端文案使用 `t()`，并以中文源字面量作为文案。在同一次变更中生成源 locale，并更新英文与葡萄牙文。
- 先用用户的表述给出结论。用带注释的目录树与数据流图解释架构：区分当前方案与提议方案，列出被移动、合并、拆分、删除的模块，并展示输入、归属、循环、持久化、输出与扩展点。
- 解释状态与并发在事前、事中、事后的表现，包括恢复（resume）与新建生命周期之间的区别。讨论代码规模时，实测当前代码，标明估算值，并说明统计是否包含测试、生成代码与空行。

## 领域技能

编辑前先阅读对应的[技能](.agents/skills/)；其领域规则优先。

| 领域 | 技能 |
|---|---|
| 供应商历史、提示词、检查点、压缩 | `cursor-prefix-stability` |
| Schema、迁移与存储查询 | `database-schema` |
| React/Tauri 桌面前端 | `frontend` |
| 本地化 | `i18n` |
| 浮层 | `floating-ui` |
| 模型下拉框 | `model-selection` |
| 发布 | `release` |
