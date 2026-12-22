# Clinical-OS · 系统不变量与运行时地基（Architectural Invariants）

[English](INVARIANTS.md) · [中文自述（`README.zh-CN.md`）](README.zh-CN.md) · [最高宪章（`AGENTS.zh-CN.md`）](AGENTS.zh-CN.md)

> **上位宪章**：本文件服从 [`AGENTS.zh-CN.md`](AGENTS.zh-CN.md)（智能水电化 · 人机带宽倒置 · 生产关系原生重构）。
>
> **定位（开源探索研究阶段）**：本项目不是注册医疗器械，不构建身份认证体系，也不提供法律意义的可靠电子签名。全系统文案**严禁使用“实名签核”或“电子签名”**，统一采用「**确认·留痕**（Confirm · Record）」。

---

## 一、三条不可妥协的系统不变量

### 不变量 1：模型写不到事实（受保护 `main` + 开放工作分支）

权限严格跟随**分支边界**走，而不靠静态格式规训捆死人工智能：

| 边界 | 谁能写 | 性质 |
|---|---|---|
| **只读真源**（指南、共识、教材、人类提供的外部参考文件） | 仅人类（原址只读） | 默认只读，不拷入病例仓 |
| **工作分支**（非 `main` 分支） | 人工智能运行时与人类完全开放权限 | 100% 自由组织与演进（可反复改、多次提交、分支内回退、多假设并发推演、随时弃用） |
| **主账本 `main`**（唯一临床事实账本） | 仅人类经 `MainGate` 合并写入；模型类型级不可写 | 不可变、单调追加、禁止回滚 |

- **分支隔离与开放工作分支**：任何涉及写入或修改病例的工作单元必须在非 `main` 分支进行；纯临床问答或学习可不建分支，同一次诊疗可在当前工作分支自由演进。运行时可按需通过工作区工具自动建病例并开非 `main` 工作分支（`main` 永远类型级不可写、`MainGate` 永不暴露给模型）。工作分支内 **100% 开放，不设目录、模板或 JSON 表单枷锁**。
- **类型级权限隔离**：内核内部严格拆分 `BranchHandle`（暴露给 Agent 运行时与工具，类型上不存在写 `refs/heads/main` 的能力）与 `MainGate`（仅由人类显式触发「确认·留痕并合并」调用）。
- **唯一不可回滚动作**：全系统唯一不可回滚的动作 = 人类经 `MainGate` 合入 `main`（过账）。

### 不变量 2：事实必须带客观验证闭环（合前红黄绿三灯门禁）

- **不污染业务文件**：工作分支内的病历正文保持纯净自由（Markdown / 纯文本），绝不为了迁就机器发明私有正文语法或塞入校验侧文件；校验结果绑定在当前分支 HEAD Commit SHA 上（提交一变，旧校验自动过期）。
- **客观证据边界**：凡可由确定性代码独立复核的外部原始对象或可复算输出，均属客观证据（逐字引文校验、确定性公式算术、时间窗计算；**标题、链接、共识名本身不算证据**）。**多模态红线**：图片、扫描件与对话附件默认仅作人工智能模型观察参考，**绝不直接作为 🟢 绿灯依据**；只有经确定性文本抽取并锚定原件 `sha256` 的纯文本对象，方可进入 `verify_quote` 链路。
- **工具即真源（确定性代码判三态）**：只有确定性代码能判定 `PASS / UNVERIFIED / FAIL`，模型只能调用验证工具、不得自宣结论，**绝不用正则或关键词去猜正文**。**缺源、原文件哈希变更或无工具校验覆盖一律诚实标 `UNVERIFIED`，严禁 fail-open 当作 `PASS`**。
- **合前只核验当前主张快照**：`verify_quote` / `calc` / `date_diff` 是纯只读查询工具，不产生隐式校验副作用；需要验真的客观主张以纯值快照存入当前工作分支合并提案的 `proposal.claims`（连同声明时的 `declared_at_head`），经 `ledger_propose` 显式声明。合前预览、校验与合并只按当前 `proposal.claims` 对磁盘 live 文件重跑确定性校验（无提案或 `claims` 为空即 0 项），零折叠、逐条保留。若 `claims` 非空但声明后 HEAD 已推进且未刷新快照即视为过期：存在 `FAIL` 仍 🔴 硬阻断，无 `FAIL` 则诚实记为 🟡 `UNVERIFIED`（过期告警，需刷新快照或勾选知情强合）。
- **合前门禁三灯策略**：
  - **🟢 `PASS`**：本次客观校验全部通过 → 正常放行。
  - **🟡 `UNVERIFIED`**：拆清两类以防「黄灯疲劳」——
    1. **证据失效/缺源/过期告警（`unverified > 0`）**：拉响黄灯告警（HTTP `428`），要求人类显式勾选知情确认强合；
    2. **⚪ 纯临床记录（`0/0/0`，无机器校验项）**：账本仍诚实记为 `UNVERIFIED`（绝不伪装成 🟢 `PASS`），但免去日常打勾仪式可直接「确认·留痕并合并」。
  - **🔴 `FAIL`**：确定性工具抓到实锤错误（如引文与原文字节不符、算术与公式算错）→ **物理硬阻断禁止合入 `main`**（HTTP `422`，即使强合开关为 `true` 亦拒绝），必须回工作分支修对重跑，或撤除错误声称后再合。
- **防「绿灯麻痹」**：`PASS` 只保证引文确实出自源文件或计算符合算式，不背书未断章取义或临床正确；审阅界面展示绿灯引文时默认直接呈现原文前后上下文，确保人类审阅零成本可见原貌。

### 不变量 3：只有人类能确认·留痕并过账（会计三分法 + 不可回滚）

- **“人”的留痕定义** = 本机 OS 账号 / 操作者标识 + 过账时间戳 + 内容哈希，仅作权责留痕。
- **人工智能起草，人类拍板**：分支收尾时，由模型自动起草合并提案（PR 摘要与过账元数据）；人类只审高信噪比的 **变更 Diff + 红黄绿校验结果 + 预填提案**，微调或确认后执行合并，不当填表机。
- **双父合并 + 引用 CAS 锁**：`MainGate` 推进 `refs/heads/main` 硬编码生成双父合并提交（使主账第一父链严格对应人工过账事件，不与工作分支中间草稿混杂），并通过 **`gix` 引用 CAS 锁事务**（`PreviousValue::MustExistAndMatch(current_main_id)`）推进，严禁回滚或覆写 `main` 历史。
- **会计三分法过账语义（`Posting-Kind`，对照 IAS 8 / CAS 28）**：
  - **正常发生 / 自然演化（`entry`）**：新增临床事实或病情随时间自然演变（可选携带经校验的 `X-Clinical-Encounter: outpatient | follow-up | inpatient | emergency | consultation`）。
  - **估计变更（`estimate-change`）**：基于新检查或新证据更新临床判断（未来适用，不否定当初合理性）。
  - **前期差错更正 / 红字冲正（`correction`）**：追溯作废原错误记录；须显式引用被冲正提交（`Corrects-Commit`，且物理校验目标必须位于 `main` 第一父链），并由 `ClinicalGatePolicy` 强制要求在 commit `body` 写明客观冲正依据；原记录永久保留在 `main` 中不可抹除。
- **双时间戳分离**：显式分离 **临床业务发生时间（`Occurred-At`）** 与 **过账确认时间（`Confirmed-At`）**，避免补录延迟扭曲临床时间窗。

> **不属于不变量（均可按需演进）**：具体 UI 形态、目录命名、性能优化手段、工作分支内部的文本组织方式。

---

## 二、核心运行时与数据地基

### A. 病例仓（纯 Rust `gix`）与仓外会话库

| 位置 | 性质 |
|---|---|
| **病例仓（`gix` 原生驱动）** | 统一由纯 Rust **`gix`** 嵌入单二进制驱动（`gix` 依赖本身以 `default-features = false` 零网络功能构建、零 C 工具链、不依赖本机外部 `git` CLI；落盘天然兼容标准 Git 仓库格式，不锁死私有数据）。`main` 为不可变事实账本，工作分支承载草稿与多路推演。 |
| **仓外会话库（Transcript）** | 完整对话流、思考流（`reasoning_content`）与工具原始轨迹以只读追加 `jsonl` 存在病例仓外的应用数据目录，**绝不塞进病例仓文件树污染 diff**。索引键使用病例仓内稳定 ID（防改名/换盘失联）；过账提交仅挂会话指针（`Session-Ref`）供溯源。 |

- **纯 ODB 操作与内存干跑**：工作分支读写、试合并与三灯体检全程走 `gix` 纯 ODB（`edit_tree` / `merge_commits`）+ 内存覆盖层干跑（`enable_object_memory`），不切换磁盘工作目录、不产生垃圾悬空对象。
- **校验报告存储**：复用 `gix` 原生 **notes** 对象（`refs/notes/verify`，锚定于提案分支 HEAD `<merge_commit>^2`），零污染病历文件树与 diff。
- **过账元数据存储**：写入合并提交尾部的标准 **trailers**（`Posting-Kind`、`Occurred-At`、`Corrects-Commit`、`Confirmed-By`、`Confirmed-At`、`Verified-Summary`、`Verified-Report-Sha256`、`Session-Ref` 及临床发行版 `X-Clinical-Encounter`）。
- **合并后分支收尾**：因 `MainGate` 双父合并已由第二父永久锚定分支历史，合入 `main` 后默认删除已合工作分支引用，保持活跃分支列表清爽。

### B. 原址只读真源引擎

- 外部参考资料**留在原处**（用户挂载只读源目录即可），不复制进病例仓；运行时按 `(相对路径, 实时 sha256)` 自动索引与验真。
- 模型通过 `search_source` / `read_source` 自主召回并阅读上下文，再由确定性 `verify_quote` 核验；**召回交给模型，不写静态词表**。
- 引文比对仅做**极薄归一化**（仅容忍跨行硬折行与连续空白差异），不做激进标点或全半角宽松匹配。
- 源缺失、路径变动或磁盘原文件哈希变更（TOCTOU）→ 立即触发 `UNVERIFIED`，失效绝不静默。
- 系统只证明“引文逐字出自该源文件”，**不为源文件本身的临床正确性背书**。

### C. 专科无关内核、标准 Plugin 与医生偏好文件

- **内核永远专科无关**：OS 内核仅维护通用病例账本、三灯门禁、只读源引擎与工具循环，绝不写入任何专科硬编码，也不向内核塞入重型 PDF/OCR 解析巨兽。
- **标准 Plugin 约定**：专科能力统一下沉为可插拔目录包，兼容开放 Plugin 目录最小集：
  - 清单：`.claude-plugin/plugin.json`（最小字段：`name` / `version` / `description` / `author`）；
  - 技能：`skills/<name>/SKILL.md`（frontmatter 宽容解析，采用渐进式披露：前缀仅放稳定排序的极短摘要索引，正文通过 `read_skill` 按需加载）；
  - 真源：`sources/` 作为插件约定只读目录自动挂载为 `plugin:<name>/<rel_path>`；
  - 外部工具：`.mcp.json` 已接入标准 MCP 客户端（支持 Stdio 与 Streamable HTTP）；超大输出落盘仓外 `mcp_outputs/`，**绝不进入 `sources/` 与 `verify_quote` 🟢 绿灯域**。
- **内置 `builtin:plugin-author` 元技能**：支持通过类型级防篡改工具 `plugin_author` 制作或更新插件；**硬红线**：`write_file` 禁止写入 `sources/` 与 `.mcp.json`——放入 `sources/` 用于验真的原文只能经 `import_source` 原样逐字节复制并锚定 `sha256`，`.mcp.json` 仅允许人类手工配置。
- **医生个人偏好单文件（`CLINICIAN.md`）**：数据目录根允许放一个**可选、纯人写、模型只读**的 Markdown 偏好文件（仅写个人偏好，不写患者事实）。仅在进程启动或新会话创建时快照进静态前缀，会话中途禁止热重载以免破坏 Prompt Cache，严禁模型自动写入。

### D. 长程 Agent 循环与 Prompt Cache 纪律

- **Prompt Cache 静态前缀律**：固定前缀（`system` + 可选 `CLINICIAN.md` + `BTreeMap` 稳定工具序 + 稳定排序的 Skill 摘要索引）不可变；严禁将动态时间戳、可变 HEAD SHA 或整篇 Skill 正文塞进公共前缀。正常轮次仅尾部追加，仅 `normalize_history` 修复异常配对与显式 `/compact` 允许开启新 epoch。Anthropic 协议严守 2~3 个稳定 `cache_control: ephemeral` 断点，OpenAI Responses 绑定会话 `prompt_cache_key`。
- **阶梯式压缩与派生视图定位**：逼近高水位或触发 `/compact` 时整段折叠压缩（完整原稿永久保留在仓外 JSONL）。**压缩摘要只是派生视图，绝不可当作账本事实引用**；引用临床事实仍须回读 `main`/工作分支或原源。
- **有界工具返回与精确局部编辑**：自有只读工具超长时绝不静默截断，必须返回有界片段并显式告知总量与分页/收窄方法；病历修改提供 `ledger_edit`（`old_string` 必须唯一匹配，防长病历整文件重抄丢失旧史）。

---

## 三、工程形态与「明确不抄清单」

### 当前形态（开发复位基线 · 基于 `LuoYin v0.1.2` 的 0 号临床标准发行版）
- **纯 Rust 前端无关临床发行版单二进制**：在编译期嵌入上游纯 Rust [`LuoYin v0.1.2`](https://github.com/wangjirong670/LuoYin) 通用内核（`luoyin-ledger` ⊂ `luoyin-runtime` ⊂ `luoyin-daemon`），自身仅维护临床装配层（`CLINICIAN.md`、`enable_plugin_author = true`、五组只读 `GET /api/doctor`）、Kernel Slot 1（`clinical_dose_unit` 与 `clinical_formulas` 跨科室确定性求值器，支持实时 `source_sha256`）、Kernel Slot 2（`ClinicalGatePolicy` 只收紧审计策略，校验 `X-Clinical-Encounter` 与红字冲正理由）、发行版自己的 restrict-only `ClinicalToolPolicy` 准入策略，以及轻量医生参考 CLI（`src/cli/*`：流式内联 REPL 含 `/timeline`、`/copy`、`/export`、`/attach`、`Ctrl+V`/`Alt+V` 剪贴板贴图、`@` 四命名空间路径补全、`/clinician`、`/doctor`、`/<skill>`；无头 `-p`；0-LLM 确定性原子子命令）。
- **机制与策略边界**：领域中立的账本、三灯门禁、Agent 循环、多模型档案、只读 `subagent` 与 MCP 观察总线由上游 `LuoYin` 单一真源承载；面向临床的交互前端（参考 CLI / Clinical-OS Studio / 任意第三方客户端）经由开放 HTTP/SSE JSON API（`/api/ledgers/*`、`/api/chat`、`/api/provider/*`、`/api/operator`、`/api/doctor`）完全解耦。
- **三大标准上游 LLM 协议 + 本地 Mock**：`openai-chat`、`openai-responses`、`anthropic-messages`（含 `LuoYin v0.1.1` 对本地 HTTP/1.0 推理服务流尾 TCP `RST` 容忍），外加离线确定性测试 Provider `mock`。

### 明确不抄清单（防跑偏护栏）
以下通用代码 Agent 或传统平台机制违背临床权责边界或过度复杂，**禁止引入 Clinical-OS 内核**：
1. **自动提炼跨会话记忆**：会绕开 `main` 与验真偷偷造出“野生临床记忆层”污染事实真相；临床事实唯一跨会话持久化载体只能是不可变 `main` 账本 + 原址只读源 + 仓外只读 Transcript。
2. **Shell 命令审批沙箱 / execpolicy**：Clinical-OS 的权限边界已是类型级工作分支隔离 + `MainGate`，不叠床架屋造第二套审批。
3. **重型 Hooks 全事件引擎**：专科扩展只靠标准 Plugin（`SKILL.md` + `sources/` + `.mcp.json`）。
4. **应用商店元数据 / 遥测 Telemetry / 云端托管会话 / 生物签名**：越出本地优先、单二进制研究定位与「确认·留痕」边界。
5. **关键词自动路由触发 Skill**：Skill 发现与调用完全交由模型读极短摘要索引自主决定，严禁写死关键词规则。
6. **独立 Checkpoint/Rewind、TodoWrite、Plan Mode**：工作分支提交历史与仓外 Transcript 恢复已天然覆盖，不另造概念。
