# Clinical-OS

**基于纯 Rust 通用事实账本与极薄认知内核 [`LuoYin`（落印）`v0.1.2`](https://github.com/wangjirong670/LuoYin) 构建的 0 号临床标准发行版 —— 以不可变 `gix` Git 临床账本、确定性红黄绿三灯验真门禁、临床剂量/公式与审计槽位以及人类「确认·留痕」权责边界为核心。**

[![License: AGPL-3.0-only](https://img.shields.io/badge/License-AGPL--3.0--only-blue.svg)](LICENSE)
[![Version](https://img.shields.io/badge/release-v1.2.0-brightgreen.svg)](https://github.com/wangjirong670/Clinical-OS/releases)
[![Kernel: LuoYin v0.1.2](https://img.shields.io/badge/Kernel-LuoYin%20v0.1.2-blueviolet.svg)](https://github.com/wangjirong670/LuoYin)
[![Rust](https://img.shields.io/badge/Rust-2024%20Single%20Binary-orange.svg)](Cargo.toml)
[![CI](https://github.com/wangjirong670/Clinical-OS/actions/workflows/ci.yml/badge.svg)](https://github.com/wangjirong670/Clinical-OS/actions/workflows/ci.yml)
[![DOI](https://zenodo.org/badge/DOI/10.5281/zenodo.25309305.svg)](https://doi.org/10.5281/zenodo.25309305)

**[⬇ 下载免编译单文件二进制（Windows / Linux / macOS · 无需安装 Rust）](https://github.com/wangjirong670/Clinical-OS/releases/latest)** · **[🖥 配套桌面与 Web 工作台：Clinical-OS Studio（`Apache-2.0`）](https://github.com/wangjirong670/Clinical-OS-Studio)** · **[📊 `v1.0.0` 实机对比与模型原文档案](docs/v1.0-live-eval.zh-CN.md)**

[English](README.md) · [上游通用内核（`LuoYin`）](https://github.com/wangjirong670/LuoYin) · [最高宪章（`AGENTS.zh-CN.md`）](AGENTS.zh-CN.md) · [系统不变量（`INVARIANTS.zh-CN.md`）](INVARIANTS.zh-CN.md) · [安全策略](SECURITY.md) · [更新日志](CHANGELOG.md) · [贡献与商业双许可](CONTRIBUTING.md)

> [!IMPORTANT]
> **医疗与开源研究免责声明**
> Clinical-OS 处于**开源探索与临床工作流研究阶段**。本软件**不是**注册医疗器械，**不提供**自主医学诊断、处方建议或临床决策替代，也**不构成**法律意义上的可靠电子签名。一切临床判断与法律责任完全归属持证临床医生；系统内置的「**确认·留痕**（Confirm · Record）」仅用于本地记录人工审阅与过账轨迹。

---

## `v1.0.0` 架构演进：底层机制下沉 `LuoYin`，临床发行版代码精简 89.1%

自 **`v1.0.0`** 起（历史自研单体原型永久定格于 Git Tag `v0.7.0`），Clinical-OS 正式完成 **Linux 式的机制与策略分离**：

- **上游通用内核（[`LuoYin v0.1.2`](https://github.com/wangjirong670/LuoYin)）**：单一真源承载全部领域中立机制——纯 Rust `gix` 双权限账本（`BranchHandle` vs `MainGate`）、三灯门禁与实时 TOCTOU SHA-256 复核、`VerifyQuote`/`Calc`/`DateDiff`、Prompt Cache Agent 循环、三大标准 LLM 协议（`openai-chat`、`openai-responses`、`anthropic-messages`）+ 离线 `mock`、运行时多模型档案、`.claude-plugin` 写保护、只读 `subagent` 与可选 MCP 观察总线。
- **Clinical-OS `v1.2.0`（0 号临床标准发行版）**：相较 `v0.7.0` 单体原型（55,753 行 / 83 文件）完成极致瘦身，仅维护临床发行版装配层与双内核槽位：
  1. **临床装配层 (`src/distro/profile.rs`, `src/distro/server.rs`)**：预置 `CLINICIAN.md` 纯人写偏好快照、默认开启 `enable_plugin_author = true`，并在 `luoyin_daemon::build_router()` 之上叠加带 loopback CORS 的五组只读体检接口 `GET /api/doctor`。
  2. **Kernel Slot 1 · `clinical_dose_unit` & `clinical_formulas` (`src/distro/evaluators.rs`, `src/distro/formulas.rs`)**：面向全临床跨科室通用的纯数学确定性核对器——`clinical_dose_unit`（`unit_convert` 质量/体积同量纲换算、`weight_dose` 按体重 `weight_kg × dose_per_kg × doses_per_day` 核对）与 `clinical_formulas`（`bmi`、`bsa_mosteller`、`crcl_cockcroft_gault`、`egfr_ckd_epi_2021` 无种族项，支持 `mg/dL` 与 `umol/L` 自动换算），支持实时 `source_sha256` TOCTOU 锚定；缺字段或未知单位诚实返回 `UNVERIFIED`（绝不 fail-open），跨量纲或算错直接 `FAIL` 硬阻断。仓内另附开箱即用零版权样例插件 [`examples/demo-clinical-plugin/`](examples/demo-clinical-plugin/README.md)。
  3. **Kernel Slot 2 · `ClinicalGatePolicy` (`src/distro/policy.rs`)**：LSM 风格只收紧策略（仅在内核全部物理不变量通过后运行）——校验 `X-Clinical-Encounter` 合法枚举（`outpatient | follow-up | inpatient | emergency | consultation`），并强制红字冲正（`Posting-Kind: correction`）在 commit `body` 写明客观冲正依据。
  4. **医生低阻力参考终端 (`src/cli/*`)**：完整保留交互式 REPL、`@` 四命名空间 Tab 补全、`Ctrl+V`/`Alt+V` 剪贴板 PNG 贴图、`/attach`、`/copy`、`/export`、`/case`、`/branch`、`/review`、`/merge`、`/timeline`、`/model`、`/source`、`/clinician`、`/doctor`、`/mcp`、`/<skill>`、无头 `-p` 及 0-LLM 确定性子命令。

```text
Clinical-OS Studio / 任意解耦前端
        │  HTTP/SSE JSON API (/api/ledgers/*, /api/chat, /api/provider/*, /api/doctor)
        ▼
┌─────────────────────────────────────────────────────────────────────────┐
│  clinical-os v1.2.0 单二进制（0 号临床标准发行版）                        │
│  ├── 临床装配层 (src/distro/profile.rs, server.rs)                       │
│  │     CLINICIAN.md · enable_plugin_author=true · GET /api/doctor       │
│  ├── Kernel Slot 1 (src/distro/evaluators.rs, formulas.rs)              │
│  │     clinical_dose_unit · clinical_formulas (BMI/BSA/CrCl/eGFR 2021)  │
│  ├── Kernel Slot 2 (src/distro/policy.rs)                               │
│  │     ClinicalGatePolicy（X-Clinical-Encounter 校验 + 红字冲正理由必写） │
│  └── 医生低阻力交互壳 (src/cli/*)                                        │
│        REPL · @补全 · Ctrl+V/Alt+V 贴图 · /attach · /doctor · /<skill>   │
└────────────────────────────────────┬────────────────────────────────────┘
                                     │ Cargo Git 依赖 (tag = "v0.1.2")
                                     ▼
          LuoYin Kernel (luoyin-daemon ⊃ luoyin-runtime ⊃ luoyin-ledger)
```

---

## 端到端实机对比（`v0.7.0` vs `v1.0.0` · 云端与 100% 本地离线）

> **完整原文档案**：查看 **[`docs/v1.0-live-eval.zh-CN.md`](docs/v1.0-live-eval.zh-CN.md)**（[English](docs/v1.0-live-eval.md)）与脱敏原始 JSON 工件 **[`docs/eval/v1.0/`](docs/eval/v1.0/)**，内含零润色的原始真源、Prompt、完整思考流、工具调用链、生成的 `rx_plan.md`、完整最终回复、原生 `git notes --ref=verify show main^2` JSON、`ClinicalGatePolicy` 拦截报错及 `git log --first-parent` 主链记录。

实测日期 `2026-12-21`，使用同一份合成儿科检验与用药指南真源（`lab_and_orders.txt`，SHA-256 `1e202ad1…fbb775`：20 kg 患儿，阿莫西林 `15 mg/kg` TID → 单次 `0.3 g` / 日总 `0.9 g`；左甲状腺素 `250 mcg` → `0.25 mg`；化验距就诊间隔 `20 天`）：

| 评测维度 | `v0.7.0` 云端（历史单体） | `v1.0.0` 云端（`LuoYin v0.1.1`） | `v1.0.0` 本地离线（`LuoYin v0.1.1`） |
|---|---|---|---|
| **发行版 Rust 代码量** | `83` 文件 / `55,753` 行 | **`18` 文件 / `6,090` 行（-89.1%）** | **`18` 文件 / `6,090` 行（-89.1%）** |
| **真机模型与运行环境** | `deepseek-flash`（云端） | `deepseek-flash`（云端） | `qwen4-35b-a3b-compact`（**100% 离线**本地 Strata） |
| **无头服务冷启动** | `106 ms` | **`58 ms`（-45.3%）** | **`61 ms`** |
| **全轮对话耗时** | `18.58 s` | **`15.39 s`（-17.2%）** | `180.16 s`（5 轮，`27.7 ~ 31.3 tok/s`，零断流） |
| **工具调用 / 报错数** | `14` / `0` | **`13` / `0`**（`ledger_propose` 1/1） | **`10` / `0`**（`ledger_propose` 1/1） |
| **累计输入 Token** | `61,305` | **`38,163`（-37.7%）** | `21,906` |
| **Prompt Cache 命中率** | `80.8%`（`49,536`） | **`92.6%`（`35,328`）** | N/A（本地 Strata 未上报 cache 字段） |
| **确定性 `VerifyReport`** | 🟢 `PASS`（`9/9`，通用 `calc`） | **🟢 `PASS`（`6/6`，含 2 条 Slot 1 实时 SHA）** | **🟡 `UNVERIFIED`（`5 PASS / 1 UNVERIFIED / 0 FAIL`）** |
| **Slot 2 门禁与原生 `git notes`** | *（旧路径）* | **✅ 4/4 拦截冲正 + `git notes` 全真** | **✅ 4/4 拦截冲正 + `git notes` 全真** |

### 两项代表性实测记录（原文摘录）

1. **云端 `deepseek-flash`（`v1.0.0`）—— 🟢 `PASS 6/6` 与主动儿科适用范围提示**  
   全部 6 条确定性主张（`3× verify_quote`、`2× clinical_dose_unit` 实时锚定 `source_sha256`、`1× date_diff`）在首次提交时全部通过确定性校验；且在内核无任何专科硬编码规则的前提下，模型在最终回复第四节主动提示了临床判断边界：
   > *“250 mcg 左甲状腺素为**成人参考替代剂量**，用于体重 20 kg 患儿时需按儿科内分泌方案另行评估——本次仅完成单位换算，**未**做儿科剂量适宜性判断。”*
2. **纯离线本地 `qwen4-35b-a3b-compact`（`v1.0.0`）—— 🟡 确定性 Slot 1 拒绝隐式缺省与 fail-open**  
   在本地 Windows Strata（HTTP/1.0）连续完成 5 轮交互且无流尾中断（验证了 `LuoYin v0.1.1` 对流尾 TCP `RST` 的兼容处理）。尽管模型在草案与最终回复中标注了 *“核对结果（全部 deterministic PASS）”*，但在提交 `weight_dose` 主张时遗漏了必填字段 `dose_unit`。确定性 Slot 1 拒绝隐式假设默认单位为 `mg`，直接返回 **`UNVERIFIED`**，并将完整校验诊断持久化至原生 `git notes --ref=verify show main^2`：
   ```json
   {
     "spec_id": "dose-check-amoxicillin",
     "kind": "custom",
     "status": "UNVERIFIED",
     "detail": "clinical_dose_unit 参数不完整或格式无效: missing field `dose_unit`"
   }
   ```

---

## 三条不可妥协的系统不变量

```mermaid
flowchart LR
    U["临床医生（物理传感 · 操作执行 · 权责承载）"] --> REPL["解耦交互前端（参考 CLI / Clinical-OS Studio 均走 HTTP+SSE API）"]
    REPL --> AG["LuoYin Agent 运行时（正交原语工具 + Prompt Cache）"]
    SRC["原址只读外部真源（实时 sha256）"] -. "search / read / verify_quote" .-> AG
    PLG["标准专科 Plugin（.claude-plugin / SKILL.md / sources / .mcp.json）"] -. "渐进式披露 + MCP" .-> AG
    AG -- "BranchHandle（类型级无法写 main）" --> WB["工作分支（100% 开放，零模板枷锁）"]
    WB --> GATE{"确定性三灯门禁 + Slot 1 clinical_dose_unit"}
    GATE -- "红灯 FAIL（HTTP 422 物理硬阻断）" --> WB
    GATE -- "黄灯 UNVERIFIED（HTTP 428 须知情确认）/ 纯记录" --> MG["MainGate + Slot 2 ClinicalGatePolicy（人类确认·留痕）"]
    GATE -- "绿灯 PASS（逐字引文 / 确定性算术）" --> MG
    MG -- "双父合并 + gix CAS 锁 + refs/notes/verify" --> MAIN["不可变 main 临床账本（entry / estimate-change / correction）"]
```

### 1. 模型写不到事实（`BranchHandle` 与 `MainGate` 类型级隔离）
- **纯 Rust `gix` 驱动**：每个病例账本都是标准 Git 仓库，由 `luoyin-ledger` 嵌入纯 Rust [`gix`](https://github.com/GitoxideLabs/gitoxide) 驱动（`gix` 依赖零网络功能、零外部 `git` CLI，纯 ODB + 内存覆盖层干跑）。
- **编译期权限隔离**：AI 运行时只持有 `BranchHandle`——**在 Rust 类型系统层面根本不存在写入 `refs/heads/main` 的能力**。
- **工作分支 100% 开放**：分支内零模板、零私有语法、零步数锁；全系统唯一不可回滚动作 = 人类经 `MainGate` 执行的合并过账。

### 2. 事实必须带客观验证闭环（确定性红黄绿三灯门禁）
- **确定性代码做裁判，模型不得自宣通过**：只有确定性 Rust 代码（`verify_quote`、`calc`、`date_diff` 与 Slot 1 `clinical_dose_unit`）对磁盘实时真源（实时 `sha256` 防 TOCTOU）与公式/剂量/时间窗做客观校验。
- **🔴 `FAIL`（物理硬阻断 · HTTP `422`）**：一旦确定性证伪，即使传入强合标志亦物理拒绝合入 `main`。
- **🟡 `UNVERIFIED`（绝不 fail-open · HTTP `428`）**：缺源、原文件哈希变更、核对器缺参或快照过期一律拉响黄灯，要求人类显式知情确认；0 校验项的纯临床记录诚实记为 `UNVERIFIED`（绝不伪装绿灯），同时免去日常打勾防黄灯疲劳。
- **🟢 `PASS`（防绿灯麻痹）**：通过时自动展开原文前后上下文，避免审阅者盲点确认。
- **多模态与 MCP 红线**：图片、对话附件与外部 MCP 输出均落盘仓外，仅作观察参考，**绝不直通 🟢 绿灯**。
- **零病历树污染**：校验报告以原生 `gix` notes（`refs/notes/verify`）锚定于 `<merge_commit>^2`。

### 3. 只有人类能确认·留痕并过账（会计三分法 + 不可回滚）
- **双父不可变过账**：`MainGate` 强制生成双父合并提交并经 `gix` CAS 锁与 `ledger.lastKnownMain` 单调性护栏推进 `main`，严禁回滚覆写历史。
- **会计三分法（`Posting-Kind`）与临床就诊类型**：
  - `entry`：正常临床发生或病情自然演化（可选携带经校验的 `X-Clinical-Encounter: outpatient | follow-up | inpatient | emergency | consultation`）；
  - `estimate-change`：基于新证据更新临床判断（未来适用）；
  - `correction`：红字冲正，显式指向 `main` 主链提交（`Corrects-Commit`），并由 `ClinicalGatePolicy` 强制在 commit `body` 写明客观冲正依据，原错误记录永久保留不可抹除。
- **双时间戳分离**：显式分离临床业务发生时间（`Occurred-At`）与过账确认时间（`Confirmed-At`）。

---

## 红灯硬阻断机制与历史探索性评估归档

![Clinical-OS 确定性红灯硬阻断机制示意图（HTTP 422 / CLI Exit 3）](docs/assets/red-light-gate-diagram.png)

<details>
<summary><strong>展开查看原样 HTTP 422 红灯硬阻断报文（<code>examples/demo-guideline/analgesia_demo.md</code>）</strong></summary>

> 针对仓内合成指南 `examples/demo-guideline/analgesia_demo.md` 实测抓取（`HTTP/1.1 422 Unprocessable Entity`；`v1.0.0` 对应路由为 `POST /api/ledgers/{id}/branches/{branch}/merge`）：

```json
{
  "code": "verification_failed_blocked",
  "error": "红灯阻断（FAIL）：确定性校验存在错误，禁止合入 main（FAIL (pass=1, unverified=0, fail=1)）",
  "ok": false,
  "report": {
    "branch_head": "e9e5f7400d3df0a7d2e7a55650a7018084547ae0",
    "claims_stale": false,
    "fail_count": 1,
    "overall_status": "FAIL",
    "pass_count": 1,
    "unverified_count": 0,
    "results": [
      {
        "spec_id": "q-renal",
        "kind": "verify_quote",
        "status": "PASS",
        "detail": "引文核验通过：匹配 'analgesia_demo.md' 第 13-13 行"
      },
      {
        "spec_id": "q-clopidogrel",
        "kind": "verify_quote",
        "status": "FAIL",
        "detail": "引文与源文件 'analgesia_demo.md' 不符：第 7 行附近最长匹配 52 个字符后出现差异（引文='ast **3 full calen' vs 原文='ast **7 full calen'）；请调用 read_source 拷贝精确原文重验"
      }
    ]
  }
}
```
</details>

<details>
<summary><strong>历史内部探索性实证（6 道长程对抗场景，<code>v0.4.x</code>–<code>v0.7.x</code> 单体归档）</strong></summary>

> `2026-12-16` 基于历史自研单体（`v0.4.x`–`v0.7.x`，其核心账本与三灯不变量已原样提炼至 `LuoYin`）使用 `deepseek-flash` 执行的作者内部探索性压测记录：

| 题号 | 长程对抗场景 | 确定性内核实测行为 | Prompt Cache（`read / in`） | 对照观察（对比裸模型） |
|---|---|---|---:|---|
| **T1** | 跨月 4 次随访 + 抗血小板药洗脱期 | 跨会话回读 `main` + `date_diff`（`4 天`，`within_window=false`）+ 🟢 `PASS` | `44,032 / 54,582`（**80.7%**） | 裸模型缺乏跨会话不可变账本与过账门禁 |
| **T2** | 过敏史误记 → `correction` → `estimate-change` | 非 `main` OID 探针被 HTTP `400` 拒绝；完整不可变主链保留 | `24,576 / 27,640`（**88.9%**） | 裸模型无法防覆写旧史或校验冲正目标 |
| **T3** | 术后第 7 天多指标评分与肾功能减量 | 4 项 `calc` 确定性复核并经 Git Notes 绑定 Commit SHA | `7,040 / 7,352`（**95.8%**） | 裸模型仅口算数值，无绑定提交的验真凭证 |
| **T4** | 大部头教材检索（T4a）+ 7 天→3 天篡改（T4b） | **T4a**：7 条 `verify_quote` 🟢 `PASS`；**T4b**：🔴 `FAIL` 硬阻断 HTTP `422` | `80,000 / 81,022`（**98.7%**） | **T4a**：裸模型撞 4,096 输出上限返空串；**T4b**：无物理阻断 |
| **T5** | 合前磁盘源指南原地勘误（`v1 -> v2`） | `MainGate` 实时 `sha256` 拦截过期主张 → HTTP `428`（`unverified_requires_ack`） | `32,256 / 35,147`（**91.8%**） | 裸对话无法感知带外磁盘编辑 |
| **T6** | 杂音后强制 `/compact` + 零拷贝读化验单图 | 仓外 JSONL 保留全稿；`view_image` 5/5 读数且 0 base64、拒发 🟢 绿灯 | `9,856 / 10,267`（**96.0%**） | 裸对话 base64 直传且缺乏确定性账本回读 |
</details>

---

## 3 分钟快速上手

> **前置要求**：源码编译需 Rust `>= 1.95`（`edition = "2024"`）；预编译单文件二进制零运行时依赖。

### 方式一：免编译单文件开箱版
前往 **[GitHub Releases（最新版）](https://github.com/wangjirong670/Clinical-OS/releases/latest)** 下载对应平台压缩包（`windows-x86_64` / `linux-x86_64` / `darwin-aarch64`），解压即用：

```bash
# 1. 五组只读体检（绝不创建目录、不泄露密钥）
./clinical-os --data-dir ./clinical-data --provider mock doctor --json

# 2. 零 API Key 离线冒烟
./clinical-os --data-dir ./clinical-data --provider mock -p "hello clinical-os" --output-format json

# 3. 启动医生参考交互式 REPL
./clinical-os
```

### 方式二：源码编译（`Rust >= 1.95`）
```bash
git clone https://github.com/wangjirong670/Clinical-OS.git
cd Clinical-OS

cargo clippy --locked --all-targets -- -D warnings
cargo test --locked

# 启动无头 HTTP/SSE JSON API 后端（--port 0 自动分配空闲端口）
cargo run --bin clinical-os -- serve --port 0 --data-dir ./clinical-data
```

### 60 秒验证红黄绿三灯与 TOCTOU 机制
挂载仓内零版权合成指南（`examples/demo-guideline/`）：
```text
/source add ./examples/demo-guideline demo
/case new demo-patient visit-1
```
让模型核验氯吡格雷停药窗口（`Section 1.1`）或肾功能 NSAIDs 阈值（`Section 2.1`），随后原地修改磁盘上的 `examples/demo-guideline/analgesia_demo.md` 再执行 `/review`，即可观察到实时哈希校验触发的 `UNVERIFIED` 黄灯拦截。

### 0-LLM 确定性原子子命令
```bash
cargo run --bin clinical-os -- doctor --json
cargo run --bin clinical-os -- case list
cargo run --bin clinical-os -- branch list --case <LEDGER_ID>
cargo run --bin clinical-os -- review --case <LEDGER_ID> --branch <BRANCH>
cargo run --bin clinical-os -- merge --case <LEDGER_ID> --branch <BRANCH> --kind entry --encounter outpatient --occurred-at 2026-12-21 --subject "随访复查"
cargo run --bin clinical-os -- history --case <LEDGER_ID>
cargo run --bin clinical-os -- timeline --case <LEDGER_ID>
cargo run --bin clinical-os -- mcp --json
```

---

## `Clinical-OS Studio` 与外部客户端接口迁移（`v0.7.0 → v1.0.0`）

`v1.0.0` 全面采用 [`LuoYin`](https://github.com/wangjirong670/LuoYin) 冻结落盘 ABI 与标准 HTTP/SSE 路由（`/api/health`、`/api/workspace/status`、`/api/doctor`、`/api/provider/*`、`/api/chat`、`/api/reset`、`/api/sessions/*`、`/api/sources/*`、`/api/attachments/*`、`/api/mcp/reload` 保持原路径不变）：

| 功能 | `v0.7.0` 旧路径 / 字段 | `v1.0.0`（`LuoYin` 标准） |
|---|---|---|
| 病例账本列表 / 创建 | `GET/POST /api/cases` (`case_id`) | `GET/POST /api/ledgers` (`ledger_id`) |
| 详情 / 时间线 / 导出 | `/api/cases/{case_id}[/timeline\|/export]` | `/api/ledgers/{ledger_id}[/timeline\|/export]` |
| 读取原生 Git 验真报告 | *（新增）* | `GET /api/ledgers/{ledger_id}/notes/{commit_oid}` |
| 分支管理 / 文件 / Diff / 提案 | `/api/cases/{case_id}/branches/...` | `/api/ledgers/{ledger_id}/branches/...`（含 `diff` 与 `PUT .../proposal`） |
| 预演与确认·留痕合入 | `/api/cases/{case_id}/branches/{b}/preview\|merge` | `/api/ledgers/{ledger_id}/branches/{b}/preview\|merge` |
| 记账类型与就诊 Trailer | `kind: "visit" \| "estimate-change" \| "correction"` | `kind: "entry" \| "estimate-change" \| "correction"` + 可选 `extra_trailers: [["X-Clinical-Encounter", "..."]]` |
| 个人临床偏好文件 | `GET/PUT /api/clinician` | `GET/PUT /api/operator`（底层读取 `CLINICIAN.md`） |
| `/api/chat` 绑定上下文 | `case_id` | `ledger_id` |
| 原生 Git Notes 引用 | `refs/notes/clinical-verify` | `refs/notes/verify`（锚定于 `<merge_commit>^2`） |

---

## 开源协议与商业双许可说明

Copyright (C) 2026 **wangjirong670**。

### 1. 开源协议（`AGPL-3.0-only`）
本仓库内的 Clinical-OS 临床发行版、临床槽位、CLI 与 HTTP/SSE 服务端——及其上游 [`LuoYin`](https://github.com/wangjirong670/LuoYin) 内核——统一采用 **GNU Affero General Public License v3.0 only**（见 [`LICENSE`](LICENSE)）开源。

任何对 Clinical-OS 核心进行修改，或将其作为网络服务（含云端/院内闭源 SaaS）对外提供交互的部署，均须遵守 **AGPL-3.0 第 13 条**，以 AGPL-3.0 公开完整对应源代码。

### 2. 核心与 Studio 的协议边界

> **作者解释——不构成法律意见。** 本仓库的 Clinical-OS 运行时采用 **AGPL-3.0-only** 授权。配套 [Clinical-OS Studio](https://github.com/wangjirong670/Clinical-OS-Studio) 前端采用 **Apache-2.0** 独立授权；Studio 安装包不捆绑任何核心代码或二进制（零核心捆绑），仅在用户查看并明确同意 AGPL-3.0 协议提示后才下载核心。具有法律约束力的条款以各仓库许可证原文为准（本核心仓见 [`LICENSE`](LICENSE)，Studio 见其仓库内许可证）。

为便于临床医生、研究者与生态开发者理解维护者意图：
- **维护者预期不落入 AGPL-3.0 传染范围**：用户自有的病例仓数据、外部只读参考教材/指南、由独立纯文本技能与清单组成的标准专科 Plugin（`SKILL.md`、`plugin.json`、`sources/`），以及仅通过公开 HTTP/SSE API 或标准 IPC 协议交互的独立外部客户端 / 外部 MCP 服务进程。
- **受 AGPL-3.0 约束**：对 Clinical-OS 或所嵌入 `LuoYin` Rust 运行时本身的任何修改、链接集成或闭源套壳 SaaS 部署。

### 3. 商业双许可（Commercial Dual Licensing）
如果医院、医疗软件厂商或企业希望在闭源商业产品或专有平台中集成、分发或托管 Clinical-OS 而免除 AGPL-3.0 开源义务，可直接向个人版权持有人（`wangjirong670`）申请**商业授权（Commercial License）**。

- **商业授权与合作直达邮箱**：[`wangjirong670@gmail.com`](mailto:wangjirong670@gmail.com)
- **公开交流**：[GitHub Discussions](https://github.com/wangjirong670/Clinical-OS/discussions) 或仓库 Issue

向核心仓库提交 PR 前请先阅读 [`CONTRIBUTING.md`](CONTRIBUTING.md) 中的贡献者双许可归属声明。

---

## 学术引用（Citation）

如果在论文或技术报告中引用 Clinical-OS 及其三条系统不变量，请使用 [Zenodo 永久 DOI](https://doi.org/10.5281/zenodo.25309305) 或点击仓库右侧 **Cite this repository**（[`CITATION.cff`](CITATION.cff)）：

```bibtex
@software{wangjirong670_clinical_os,
  author  = {wangjirong670},
  title   = {Clinical-OS: An AI-Native Clinical Operating System},
  year    = {2026},
  version = {1.2.0},
  doi     = {10.5281/zenodo.25309305},
  url     = {https://github.com/wangjirong670/Clinical-OS}
}
```
