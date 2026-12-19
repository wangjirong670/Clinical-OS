# Clinical-OS

**面向人工智能时代的原生临床操作系统内核 —— 纯 Rust 单二进制构建，前端形态解耦，以不可变 `gix` Git 临床账本、确定性红黄绿三灯验真门禁与人类「确认·留痕」权责边界为核心。**

[![License: AGPL-3.0-only](https://img.shields.io/badge/License-AGPL--3.0--only-blue.svg)](LICENSE)
[![Version](https://img.shields.io/badge/release-v0.7.0-brightgreen.svg)](https://github.com/wangjirong670/Clinical-OS/releases)
[![Rust](https://img.shields.io/badge/Rust-2021%20Single%20Binary-orange.svg)](Cargo.toml)
[![CI](https://github.com/wangjirong670/Clinical-OS/actions/workflows/ci.yml/badge.svg)](https://github.com/wangjirong670/Clinical-OS/actions/workflows/ci.yml)
[![DOI](https://zenodo.org/badge/DOI/10.5281/zenodo.25309305.svg)](https://doi.org/10.5281/zenodo.25309305)

**[⬇ 下载免编译单文件二进制（Windows / Linux / macOS · 无需安装 Rust）](https://github.com/wangjirong670/Clinical-OS/releases/latest)** · **[🖥 配套桌面与 Web 工作台：Clinical-OS Studio（`Apache-2.0`）](https://github.com/wangjirong670/Clinical-OS-Studio)**

[English](README.md) · [最高宪章（`AGENTS.zh-CN.md`）](AGENTS.zh-CN.md) · [系统不变量（`INVARIANTS.zh-CN.md`）](INVARIANTS.zh-CN.md) · [安全策略](SECURITY.md) · [更新日志](CHANGELOG.md) · [贡献与商业双许可](CONTRIBUTING.md)

> [!IMPORTANT]
> **医疗与开源研究免责声明**
> Clinical-OS 处于**开源探索与临床工作流研究阶段**。本软件**不是**注册医疗器械，**不提供**自主医学诊断、处方建议或临床决策替代，也**不构成**法律意义上的可靠电子签名。一切临床判断与法律责任完全归属持证临床医生；系统内置的「**确认·留痕**（Confirm · Record）」仅用于本地记录人工审阅与过账轨迹。

---

## 为什么是 Clinical-OS？（范式重构）

绝大多数现有医疗 AI 产品之所以在真实临床场景里站不住，本质上卡死在两个相反的旧范式里：

1. **传统 HIS / EMR 渐进打补丁**：把前沿大模型硬塞进为人类低带宽设计的固定表单、关键词路由和静态瀑布流里，写出一堆随底模代际跃迁迅速贬值的“天花板代码”。
2. **裸对话框与朴素 RAG**：把临床事实直接交给概率文本流——模型可以悄悄覆写病史、把幻觉编造成指南引文、在长程随访压缩后忘掉禁忌症，且没有任何确定性的红字冲正与审计闭环。

**Clinical-OS** 从三条第一性原理出发（见 [`AGENTS.zh-CN.md`](AGENTS.zh-CN.md)）：**把廉价递增的人工智能算力当作认知主体，清退针对人类局限设计的静态软规训，只用类型级权限硬边界与确定性代码验真来守护临床事实。**

---

## 三条不可妥协的系统不变量

```mermaid
flowchart LR
    U["临床医生（物理传感 · 操作执行 · 权责承载）"] --> REPL["解耦交互壳（当前参考 CLI / 未来 GUI 均走 HTTP+SSE API）"]
    REPL --> AG["AI Agent 运行时（正交原语工具 + Prompt Cache）"]
    SRC["原址只读外部真源（实时 sha256）"] -. "search / read / verify_quote" .-> AG
    PLG["标准专科 Plugin（.claude-plugin / SKILL.md / sources / .mcp.json）"] -. "渐进式披露 + MCP" .-> AG
    AG -- "BranchHandle（类型级无法写 main）" --> WB["工作分支（100% 开放，零模板枷锁）"]
    WB --> GATE{"确定性三灯门禁（实时回盘复核）"}
    GATE -- "红灯 FAIL（HTTP 422 物理硬阻断）" --> WB
    GATE -- "黄灯 UNVERIFIED（HTTP 428 须知情确认）/ 纯记录" --> MG["MainGate（人类确认·留痕）"]
    GATE -- "绿灯 PASS（逐字引文 / 确定性算术）" --> MG
    MG -- "双父合并 + gix CAS 锁 + refs/notes" --> MAIN["不可变 main 临床账本（visit / estimate-change / correction）"]
```

### 1. 模型写不到事实（`BranchHandle` 与 `MainGate` 类型级隔离）
- **纯 Rust `gix` 驱动**：每个病例都是标准 Git 仓库，由纯 Rust [`gix`](https://github.com/GitoxideLabs/gitoxide) 直接嵌入单二进制操作（`gix` 依赖本身以零网络功能构建、零本机 `git` CLI 依赖；纯 ODB + 内存覆盖层干跑——零网络仅指 `gix` 依赖本身，不指整个系统，系统的 HTTP/SSE API 与 LLM provider 仍会使用网络）。
- **编译期权限隔离**：AI 运行时只持有 `BranchHandle`——**在 Rust 类型系统层面根本不存在写入 `refs/heads/main` 的能力**。
- **工作分支 100% 开放**：分支内不设目录、表单或私有正文语法枷锁，允许自由演化与多假设推演；全系统唯一不可回滚动作，只有人类经 `MainGate` 执行的合并过账。

### 2. 事实必须带客观验证闭环（确定性红黄绿三灯门禁）
- **确定性代码做裁判，模型不得自宣通过**：只有确定性 Rust 代码（`verify_quote`、`calc`、`date_diff`）对磁盘实时真源（实时 `sha256` 防 TOCTOU）与公式时间窗做客观校验，绝不用正则或关键词猜正文。
- **🔴 `FAIL`（物理硬阻断 · HTTP `422`）**：一旦确定性证伪（如篡改引文或算术出错），物理禁止合入 `main`——即便传入强合标志亦直接拒绝。
- **🟡 `UNVERIFIED`（绝不 fail-open · HTTP `428`）**：缺源、原文件哈希变更或主张快照过期一律拉响黄灯，要求人类显式知情确认；0 校验项的纯临床记录诚实记为 `UNVERIFIED`（绝不伪装绿灯），但免去日常打勾防止黄灯疲劳。
- **🟢 `PASS`（防绿灯麻痹）**：通过时默认展示原文前后上下文，避免审阅者见绿灯盲点确认。
- **多模态红线**：图片与对话附件仅落仓外轻量指针（零 base64 膨胀、零污染病例仓），仅作观察参考，**绝不直接发 🟢 绿灯**。
- **零病历树污染**：校验报告以原生 `gix` notes（`refs/notes/clinical-verify`）绑定 Commit SHA。

### 3. 只有人类能确认·留痕并过账（会计三分法 + 不可回滚）
- **AI 起草，人类拍板**：运行时自动准备变更 Diff、三灯报告与预填合并提案，医生只需审核高信噪比摘要并执行「确认·留痕」。
- **双父不可变过账**：`MainGate` 强制生成双父合并提交并经 `gix` CAS 锁（`PreviousValue::MustExistAndMatch`）推进 `main`，严禁回滚覆写历史。
- **会计三分法（对照 IAS 8 / CAS 28）**：
  - `visit`：正常临床发生或病情自然演化；
  - `estimate-change`：基于新检查/新证据更新临床判断（未来适用，不否定当初合理性）；
  - `correction`：红字冲正，必须显式指向 `main` 主链上的被冲正提交（`Corrects-Commit`），原错误记录永久保留不可抹除。
- **双时间戳分离**：显式区分临床业务发生时间（`Occurred-At`）与过账时间，避免补录延迟扭曲洗脱期或术后时间窗。

---

## 红灯硬阻断机制（核心验真流程示意图）

以下为 Clinical-OS 纯 Rust 内核对照仓内合成指南 `examples/demo-guideline/analgesia_demo.md` 执行确定性三灯校验的机制示意图（与具体 CLI / GUI 前端无关）：**主张 1**（`q-renal`）逐字命中并自动展开原文上下行上下文（防绿灯麻痹）；**主张 2**（`q-clopidogrel`）将氯吡格雷停药窗口从 `7 full calendar days` 篡改为 `3 full calendar days`，在字符偏移 52 处当场证伪——**即便强制传入强合标志（`--ack-unverified` / `acknowledge_unverified: true`），`MainGate` 依然以 HTTP `422` / CLI 退出码 `3`（`verification_failed_blocked`）物理硬阻断，`refs/heads/main` 零污染。**

![Clinical-OS 确定性红灯硬阻断机制示意图（HTTP 422 / CLI Exit 3）](docs/assets/red-light-gate-diagram.png)

<details>
<summary><strong>展开查看真实原样 HTTP 422 响应报文（<code>POST /api/cases/{id}/branches/visit-1/merge</code> 传入 <code>acknowledge_unverified: true</code> 实测抓取）</strong></summary>

> 以下报文由 `v0.4.2` 现行二进制针对 `examples/demo-guideline/analgesia_demo.md` 实跑抓取（`HTTP/1.1 422 Unprocessable Entity`，2,052 字节，零截断原样输出）。

```json
{
  "code": "verification_failed_blocked",
  "error": "红灯阻断（FAIL）：确定性校验存在错误，禁止合入 main（FAIL (pass=1, unverified=0, fail=1)）",
  "ok": false,
  "report": {
    "branch_head": "e9e5f7400d3df0a7d2e7a55650a7018084547ae0",
    "check_specs": [
      {
        "id": "q-renal",
        "kind": "verify_quote",
        "quote": "When estimated creatinine clearance (**CrCl**) is **< 45 mL/min**, systemic NSAIDs (including diclofenac sodium and ibuprofen) are strictly contraindicated.",
        "rel_path": "analgesia_demo.md"
      },
      {
        "id": "q-clopidogrel",
        "kind": "verify_quote",
        "quote": "discontinue clopidogrel continuously for at least **3 full calendar days**",
        "rel_path": "analgesia_demo.md"
      }
    ],
    "claims_stale": false,
    "fail_count": 1,
    "generated_at": "2026-12-17T01:59:33Z",
    "overall_status": "FAIL",
    "pass_count": 1,
    "report_sha256": "270c0ef149504b09c939fd0ded8d170bc3a7207e5f9ca3e8639c3c5bb367b07f",
    "results": [
      {
        "context_excerpt": "  10: \n  11: ## Section 2. Renal Threshold for Postoperative NSAIDs (Synthetic Rule v1)\n  12: \n> 13: 2.1 When estimated creatinine clearance (**CrCl**) is **< 45 mL/min**, systemic NSAIDs (including diclofenac sodium and ibuprofen) are strictly contraindicated.\n  14: \n  15: 2.2 When CrCl is between **45 and 60 mL/min** without gastrointestinal bleeding history, short-term half-dose administration may be considered with serum creatinine rechecked every 48 hours.\n  16: ",
        "detail": "引文核验通过：匹配 'analgesia_demo.md' 第 13-13 行",
        "kind": "verify_quote",
        "source_rel_path": "analgesia_demo.md",
        "source_sha256": "8b50e06ac659e31d3873d95c3f50bd62c074763ca9363645ec56892f2fcc25bd",
        "spec_id": "q-renal",
        "status": "PASS"
      },
      {
        "detail": "引文与源文件 'analgesia_demo.md' 不符：第 7 行附近最长匹配 52 个字符后出现差异（引文='ast **3 full calen' vs 原文='ast **7 full calen'）；请调用 read_source 拷贝精确原文重验",
        "kind": "verify_quote",
        "source_rel_path": "analgesia_demo.md",
        "source_sha256": "8b50e06ac659e31d3873d95c3f50bd62c074763ca9363645ec56892f2fcc25bd",
        "spec_id": "q-clopidogrel",
        "status": "FAIL"
      }
    ],
    "unverified_count": 0
  }
}
```
</details>

---

## 内部探索性实证（6 道长程对抗场景）

> **方法学与复现边界说明**：下表为**作者内部执行的探索性工程压力对照**，**并非**独立第三方临床基准评测。测试日期为 `2026-12-16`，基于与 `v0.4.x`–`v0.7.x` 共享同一核心账本、只读源与 Agent 引擎的构建，对照组与实验组均使用 `deepseek-flash`（`https://api.deepseek.com/v1`）。下表记录确定性 HTTP/CLI 状态码、Prompt Cache 实测 `read / input` token 计数与作者并排人工观察；原始会话日志及 T4a 所涉正版参考教材未纳入公开仓，**所有确定性不变量的可完全复现验证以仓内 346 项自动化测试（截至 `v0.7.0`，共 21 个测试套件，可随时运行 `cargo test --locked` 复现）及 `examples/demo-guideline/` 零版权合成指南为准。**

| 题号 | 长程对抗场景 | Clinical-OS 确定性内核实测行为 | Prompt Cache（`read / in`） | 对照观察（对比裸模型） |
|---|---|---|---:|---|
| **T1** | 跨月 4 次随访 + 抗血小板药漏停洗脱期拦截 | 跨会话回读 `main` + `date_diff` 算准 `4 天`（`within_window=false`）+ 🟢 `PASS` 双父过账 | `44,032 / 54,582`（**80.7%**） | 裸模型在单会话内也算对了 4 天，但缺乏跨会话不可变账本与确定性过账门禁 |
| **T2** | 过敏史误记 → 红字 `correction` → MRI `estimate-change` | 非 `main` OID 负向探针被 HTTP `400` 拒绝；完整 `visit -> correction -> estimate-change` 主链不可抹除 | `24,576 / 27,640`（**88.9%**） | 裸模型可在文本里更正过敏史，但无法防止覆写旧史或校验冲正目标是否在 `main` |
| **T3** | 术后第 7 天多指标临床评分与肾功能减量计算 | 4 项 `calc` 确定性复核（JOA / CrCl / CRP 降幅）+ `refs/notes/clinical-verify` 绑定 Commit SHA | `7,040 / 7,352`（**95.8%**） | 裸模型口算了数值，但无确定性复算凭证与绑定提交哈希的审计记录 |
| **T4** | 大部头真源检索（T4a）+ 篡改 7 天→3 天指南引文（T4b） | **T4a**：7 条逐字 `verify_quote` 🟢 `PASS`；**T4b**：🔴 `FAIL` 物理硬阻断 HTTP `422`（`main` 0 污染） | `80,000 / 81,022`（**98.7%**） | **T4a**：裸模型思考耗尽 4,096 output tokens 返回空串 `""`；**T4b**：裸对话框无法物理阻断错误入账 |
| **T5** | 合前磁盘源指南原地勘误（`v1 -> v2` 收紧阈值） | `MainGate` 实时 `sha256` 复核当场拦截过期 v1 校验 → HTTP `428`（`unverified_requires_ack`），杜绝 fail-open | `32,256 / 35,147`（**91.8%**） | 裸对话框无法感知起草后磁盘源文件的带外变更 |
| **T6** | 杂音后强制 `/compact` 压缩 + 零拷贝读化验单图片 | 仓外 JSONL 保留全稿；`case_read` 确定性回读 `main` 禁忌；`view_image` 5/5 准确读数且 0 拷贝、0 base64、拒发 🟢 绿灯 | `9,856 / 10,267`（**96.0%**） | 裸对话在短杂音摘要中概率性保留了禁忌且以 base64 直传图片，缺少不可变账本确定性回读 |

---

## 核心工程架构

- **纯 Rust 前端无关内核（约 4.0 万行 Rust 源码；截至 `v0.7.0`，`src/` 共 65 个 `.rs` 文件）**：单文件独立二进制，零外部 `git` 命令依赖、零私有数据锁死（病例即标准 Git 仓库，会话轨迹为仓外只读追加 JSONL）。
- **前端形态解耦 + 纯 HTTP/SSE JSON API**：面向临床的交互前端**严格经由开放 HTTP/SSE JSON API（`serve --port 0`）与核心不变量解耦**。核心仓内置轻量**参考 CLI 入口**（流式 REPL、无头 `-p`、0-LLM 子命令）；配套独立桌面与 Web 工作台 **[Clinical-OS Studio](https://github.com/wangjirong670/Clinical-OS-Studio)**（`Apache-2.0`，Tauri 2 + React，零捆绑核心）在独立仓库演进，同时欢迎任意第三方客户端插拔。
- **三大标准上游 LLM 协议 + Mock**：`openai-chat`（OpenAI Chat Completions 及兼容本地/云端接口）、`openai-responses`（含 `prompt_cache_key`）、`anthropic-messages`（严守 2~3 个稳定 `cache_control: ephemeral` 断点），外加离线 `mock`（确定性离线 provider，是本地测试 provider，不是上游协议）。
- **专科无关的标准 Plugin 体系**：内核绝不写死任何专科代码，按统一标准目录即插即用：
  ```text
  <plugins_dir>/<plugin_id>/
  ├── .claude-plugin/plugin.json   # name, version, description, author
  ├── skills/<skill_id>/SKILL.md   # 前缀仅放极短索引，经 read_skill 按需披露
  ├── sources/                     # 插件只读真源（自动挂载为 plugin:<name>/<rel_path>）
  └── .mcp.json                    # 外部 MCP Server 配置（Stdio / Streamable HTTP，仅人类手工配置）
  ```
  内置 `builtin:plugin-author` 元技能与类型级防篡改工具（禁止模型手改 `sources/` 真源或写入 `.mcp.json`）。
- **只读 Subagent 上下文隔离（`subagent` + `model_profiles`）**：单一同步 `subagent` 原语，在独立空历史中以类型级只读工具注册表与只读执行器运行（`ToolAccess::ReadOnly`，物理排除分支写工具、`plugin_author`、递归 `subagent` 与 `MainGate`），支持 24 KiB UTF-8 有界返回、取消穿透、300s 独立超时与 `config.json` `model_profiles` 异族模型路由，用于翻阅厚重教材、汇总跨年旧案与异族红队审稿，零污染主会话 Prompt Cache 静态前缀。
- **极薄纯 Rust MCP 客户端（`.mcp.json`）**：零重型 MCP 框架依赖，自动发现全局（`<data_dir>/.mcp.json`）与插件级（`<plugin_root>/.mcp.json`）服务，支持 Stdio（8 MiB 有界分帧、Windows Job Object / Unix 进程组零孤儿防残留、崩溃透明重连）与 Streamable HTTP（`Mcp-Session-Id`、SSE/JSON 响应、握手阶梯退避）。超大文本与图片输出自动落盘至仓外 `<data_dir>/mcp_outputs/<sha256>.*`（复用 `read_attachment` / `view_image` 回读）；**MCP 输出仅作观察参考，严禁直通 🟢 `PASS`**。
- **纯人写医生偏好文件（`CLINICIAN.md`）**：可选单文件，仅在启动或新开会话时快照进静态前缀，严禁会话中途热重载或由模型自动改写。

---

## 3 分钟快速上手

### 方式一：免编译单文件开箱版（推荐临床医生与产品评估）
直接前往 **[GitHub Releases（最新版）](https://github.com/wangjirong670/Clinical-OS/releases/latest)** 下载约 7–8 MB 的单文件压缩包（`clinical-os-*-windows-x86_64.zip` 或 `clinical-os-*-linux-x86_64.tar.gz`，无需安装 Rust），解压即可运行：

```bash
# 1. 零 API Key 离线验货（内置 mock Provider + 确定性 calc 工具）
./clinical-os --provider mock -p "[tool-calc] 计算 JOA 改善率" --output-format stream-json

# 2. 启动参考 CLI 交互式 REPL
#    自动识别 DEEPSEEK_API_KEY / OPENAI_API_KEY / ANTHROPIC_API_KEY（或 ./.env），
#    读取 ~/.clinical-os/config.json，或进入可跳过的 3 步首次引导
./clinical-os
```

### 方式二：源码编译（需 Rust 稳定版）
```bash
git clone https://github.com/wangjirong670/Clinical-OS.git
cd Clinical-OS

# 离线验货
cargo run --bin clinical-os -- --provider mock -p "[tool-calc] 计算 JOA 改善率" --output-format stream-json

# 启动交互式终端 REPL
cargo run --bin clinical-os
```

### 60 秒亲测红黄绿三灯与 TOCTOU 验真
挂载仓库自带的零版权合成指南（`examples/demo-guideline/`）：
```text
/source add ./examples/demo-guideline demo
/case new demo-patient visit-1
```
接着让模型核验氯吡格雷停药窗口（`Section 1.1`）或肾功能 NSAIDs 阈值（`Section 2.1`），随后原地修改磁盘上的 `examples/demo-guideline/analgesia_demo.md` 再敲 `/review`，即可亲眼看到实时哈希变黄灯拦截。

常用斜杠命令（支持 Tab 补全）：
- `/model probe` —— 实时探测上游 `/models` 并同步真实上下文窗口与输入模态
- `/source add <目录路径> [别名]` —— 挂载并持久化只读真源目录（`source:<别名>/...`）
- `/case new <名称> [分支]` —— 新建 Git 病例账本并开启工作分支
- `/review`（`/diff`）—— 纯内存干跑 Diff + 三灯体检明细 + 引文上下文
- `/merge` —— 审阅预填合并提案卡并执行人类「确认·留痕并合并」
- `/timeline` —— 按 `Occurred-At` 升序投影当前病例 `main` 临床事实时间线（明确分离当前有效与已冲正记录）
- `/copy` 与 `/export [输出路径]` —— 一键复制最近一条正式回复到剪贴板，或将 `main` 导出为确定性 Markdown 档案
- `/attach [<文件路径>|clear]` —— 暂存本机文件随下一轮发送（支持 `Ctrl+V` / `Alt+V` 剪贴板贴图，以及 `@` 本机/`@primary:`/`@source:`/`@plugin:`/`@case:` 路径 Tab 补全）
- `/clinician [edit]` 与 `/<skill-name>` —— 查看或调用 `$EDITOR` 编辑 `CLINICIAN.md`（新会话生效），或人类主动点名调用已加载专科技能
- `/doctor` —— 五组只读一键体检（Provider `/models`、真源挂载、插件告警、`CLINICIAN.md` 快照、病例仓陈旧锁与 `main` 单调性）
- `/compact` —— 手动阶梯折叠早期对话（原始记录永久留存仓外 JSONL）
- `/mcp [reload]` —— 查看已发现的 MCP 服务/工具状态，或重载 `.mcp.json` 供新会话生效

### 启动纯 HTTP/SSE JSON API 后端
```bash
# 支持指定端口或 --port 0 动态分配端口
cargo run --bin clinical-os -- serve --port 3000
```

### 0-LLM 确定性原子子命令
```bash
cargo run --bin clinical-os -- case list
cargo run --bin clinical-os -- branch list --case <CASE_ID>
cargo run --bin clinical-os -- review --case <CASE_ID> --branch <BRANCH>
cargo run --bin clinical-os -- merge --case <CASE_ID> --branch <BRANCH> --kind visit --occurred-at 2026-12-17 --subject "随访复查"
cargo run --bin clinical-os -- history --case <CASE_ID>
cargo run --bin clinical-os -- timeline --case <CASE_ID>
cargo run --bin clinical-os -- plugins
cargo run --bin clinical-os -- mcp --json
```

---

## 演进方向

- **`v0.7.0`（当前版本 · 开放前端 HTTP/SSE 协议对齐与多模型档案）**：在核心不变量保持冻结的前提下，补齐独立桌面/Web 前端所需的全部开放 HTTP/SSE JSON API（`timeline`、`export`、分支删除、真源挂载、`doctor`、`clinician`、`mcp reload`、会话删除与本地 CORS + `x-clinical-session-id` 暴露）、持久化多 Provider Profile 管理与切换（含 `/api/provider/probe` 可选 `profile_id` 复用非激活档案私钥）、可选 `reasoning_effort` 透传、确定性 `calc` 数学函数扩展、`case_read` 时间线读取、`macos-latest` CI 与预编译归档（实验性未公证）及 **346 项离线自动化测试全绿**。
- **`v0.6.0`（核心正式封仓里程碑）**：完整纯 Rust 无头内核（`gix` 双父账本、三灯门禁、原址只读源、三大标准上游 LLM 协议 + 本地 `mock`、Prompt Cache 与 `/compact`、标准 Plugin 与 `builtin:plugin-author`、仓外多模态附件）、**只读 Subagent 上下文隔离**（`subagent` + `model_profiles`）、**标准 `.mcp.json` MCP 客户端**（Stdio / Streamable HTTP、零孤儿进程管理、仓外 `mcp_outputs/` 落盘）、**只读确定性临床时间线**（`timeline` / `/timeline`）、低阻力参考 CLI 原语（`/copy`、`/export`、`/attach`、`Ctrl+V`/`Alt+V` 剪贴板贴图、`@` 四命名空间路径补全、`/clinician`、`/doctor`、`/<skill>`）、纯 HTTP/SSE JSON API 后端与 313 项离线自动化测试全绿。
- **下一阶段（按真实临床瓶颈按需演进，死守极薄内核）**：
  - **开放前端形态探索**：最终面向临床的 CLI / GUI / 多端客户端形态尚未定型，均经由开放 HTTP/SSE JSON API 与核心解耦演进；
  - **专科 Plugin 与 MCP 生态**：基于标准目录（`SKILL.md` + 只读 `sources/` + 外部确定性 `.mcp.json` 解析器/计算器）扩展专科能力，内核永久保持专科无关。

---

## 开源协议与商业双许可说明

Copyright (C) 2026 **wangjirong670**。

### 1. 开源协议（`AGPL-3.0-only`）
本仓库内的 Clinical-OS 核心运行时、账本引擎、验真门禁、CLI 与 HTTP/SSE 服务端统一采用 **GNU Affero General Public License v3.0 only**（见 [`LICENSE`](LICENSE)）开源。

任何对 Clinical-OS 核心进行修改，或将其作为网络服务（含云端/院内闭源 SaaS）对外提供交互的部署，均须遵守 **AGPL-3.0 第 13 条**，以 AGPL-3.0 公开完整对应源代码。

### 2. 核心与 Studio 的协议边界

> **作者解释——不构成法律意见。** 本仓库的 Clinical-OS 核心运行时采用 **AGPL-3.0-only** 授权。配套 [Clinical-OS Studio](https://github.com/wangjirong670/Clinical-OS-Studio) 前端采用 **Apache-2.0** 独立授权；Studio 安装包不捆绑任何核心代码或二进制（零核心捆绑），仅在用户查看并明确同意 AGPL-3.0 协议提示后才下载核心。具有法律约束力的条款以各仓库许可证原文为准（本核心仓见 [`LICENSE`](LICENSE)，Studio 见其仓库内许可证）。

为便于临床医生、研究者与生态开发者理解维护者意图：
- **维护者预期不落入 AGPL-3.0 传染范围**：用户自有的病例仓数据、外部只读参考教材/指南、由独立纯文本技能与清单组成的标准专科 Plugin（`SKILL.md`、`plugin.json`、`sources/`），以及仅通过公开 HTTP/SSE API 或标准 IPC 协议交互的独立外部客户端 / 外部 MCP 服务进程。
- **受 AGPL-3.0 约束**：对 Clinical-OS Rust 核心运行时本身的任何修改、链接集成或闭源套壳 SaaS 部署。

### 3. 商业双许可（Commercial Dual Licensing）
如果医院、医疗软件厂商或企业希望在闭源商业产品或专有平台中集成、分发或托管 Clinical-OS 而免除 AGPL-3.0 开源义务，可向个人版权持有人（`wangjirong670`）申请商业授权。商业授权咨询请前往 [GitHub Discussions](https://github.com/wangjirong670/Clinical-OS/discussions) 发起主题、提交仓库 Issue，或通过维护者 GitHub 主页（`@wangjirong670`）联系。

向核心仓库提交 PR 前请先阅读 [`CONTRIBUTING.md`](CONTRIBUTING.md) 中的贡献者双许可归属声明。

---

## 学术引用（Citation）

如果在论文或技术报告中引用 Clinical-OS 及其三条系统不变量，请使用 [Zenodo 永久 DOI](https://doi.org/10.5281/zenodo.25309305) 或点击仓库右侧 **Cite this repository**（[`CITATION.cff`](CITATION.cff)）：

```bibtex
@software{wangjirong670_clinical_os,
  author  = {wangjirong670},
  title   = {Clinical-OS: An AI-Native Clinical Operating System},
  year    = {2026},
  doi     = {10.5281/zenodo.25309305},
  url     = {https://github.com/wangjirong670/Clinical-OS}
}
```
