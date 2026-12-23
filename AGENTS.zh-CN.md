# Clinical-OS · AGENTS.md（最高宪章与第一性原理）

[English](AGENTS.md) · [中文自述（`README.zh-CN.md`）](README.zh-CN.md) · [系统不变量（`INVARIANTS.zh-CN.md`）](INVARIANTS.zh-CN.md)

> **定位**：本文件是 `Clinical-OS`（基于上游通用内核 [`LuoYin`](https://github.com/wangjirong670/LuoYin) 构建的 **0 号临床标准发行版**）的最高公理与范式边界，位于 [`INVARIANTS.zh-CN.md`](INVARIANTS.zh-CN.md) 之上。凡与本文件冲突的旧范式习惯、越界改动或补丁方案，**直接一票否决**。

---

## 一、三条第一性原理

1. **智能水电化（要素供给）**：推理智能是能力单调增强、边际成本单调递减的公用事业。顺着能力斜率用动态算力替代静态规则，杜绝随底模迭代即刻贬值的“天花板代码”（关键词路由、意图分类器、硬编码症状树、三段瀑布流）。
2. **人机带宽倒置（主客分工）**：把高维认知、临床关联与工具调度交还 AI 运行时；**只造正交原语工具与类型级权限硬边界**，严禁在 System Prompt 或工具 `description` 中塞保姆式流程说教；人类聚焦**物理传感**（面诊/查体）、**操作执行**与**权责承载**（对客观事实定稿确权）。
3. **生产关系原生重构（范式边界）**：抛弃传统 HIS/EMR 的表单锁、私有格式与渐进补丁，以**极薄运行时 + 上游标准件 + 客观验证闭环**（只做确定性事实校验与算术复核，绝不装作医学专家审推理）原生重建底座。

> **总纲**：以廉价递增的 AI 算力为认知主体，清退针对人类局限的静态规训，按新生产力原生重建运行时与数据底座。

### 范式参考锚点（反旧范式漂移）
- 凡涉及 Agent 循环、工具抽象、配置与会话、Plugin 扩展与终端/多端分离架构，一律对标现代 AI-Native Agent 运行时与开放上游协议（极简正交原语、纯 Rust 核心引擎、CLI/纯 API 后端分离、标准 Plugin 与 MCP 约定），严禁滑回传统医疗软件（HIS/EMR）的静态表单与瀑布流惯性。
- 任何偏离通用 Agent 范式的有意识分叉，仅允许发生在 [`INVARIANTS.zh-CN.md`](INVARIANTS.zh-CN.md) 所规定的三条临床不变量与「明确不抄清单」。

---

## 二、五条系统铁律（Distro 边界尺子）

生态严格单向分层：`Clinical-OS Studio (UI)` → **`Clinical-OS (Distro)`** → `LuoYin (Kernel)`。本仓处于中间发行版层，必须严守五条铁律：

1. **机制归内核，策略归发行版**：底层账本、三灯引擎、Agent 循环、多模型协议、MCP 总线与只读 Subagent 由上游 `LuoYin` 单一真源承载，**绝不回流复制内核代码**；本仓只维护极薄临床装配层、双 Kernel 槽位（Slot 1：`clinical_dose_unit` / `clinical_formulas`；Slot 2：`ClinicalGatePolicy`）、准入策略（`ClinicalToolPolicy`）、临床体检（`/api/doctor`）与医生参考终端（`src/cli/`）。
2. **用户态优先（承接而非倒灌）**：面向临床工作流或前端管理面的附加路由，挂载在 `luoyin-daemon` 的 `build_router()` 外层即可，**绝不为了某个 CLI/GUI 便利去倒灌膨胀 `LuoYin` 内核**。
3. **单向依赖与单调收紧**：本仓通过 `LuoYin` 公开槽位**只收紧、不放宽**（例如 `ClinicalToolPolicy` 仅放行显式声明只读的 MCP 工具、`ClinicalGatePolicy` 要求红字冲正写明客观依据），绝不绕开或削弱内核不变量。
4. **先下放，后上浮**：拿不准是否该进内核的新能力，一律先在本发行版内实验验证；只有跨领域通用且放外层会破坏安全/一致性时，才考虑提请上游 `LuoYin` 升格。
5. **公开 Tag 不可变 & 联调后置发版**：严禁覆写已发布远端 Tag；跨仓改动必须先在分支内用本地 `[patch]`/`path` 联调跑绿，确认边界后再按 `LuoYin tag → Clinical-OS bump → Studio align` 顺序单向发版。

---

## 三、不可妥协的工程红线

> 完整规范见 [`INVARIANTS.zh-CN.md`](INVARIANTS.zh-CN.md)，核心红线速查如下：

1. **不变量 1 · 模型写不到事实**：权限跟分支走——模型类型级写不到 `refs/heads/main`（`BranchHandle` 与 `MainGate` 硬隔离）；工作分支 100% 开放，无私有语法或表单锁；全系统唯一不可回滚动作 = 经 `MainGate` 双父合入 `main`。
2. **不变量 2 · 确定性验真三灯门禁**：仅确定性代码判 `PASS / UNVERIFIED / FAIL`（严禁正则/关键词猜正文或激进标点归一化）；🔴 `FAIL` 硬阻断（HTTP `422`）、🟡 `UNVERIFIED` 绝不 fail-open（缺源/哈希变更/主张过期须人类显式知情确认；0 项纯临床记录诚实记 `UNVERIFIED` 且免打勾防黄灯疲劳）、🟢 `PASS` 放行并自动展开原文上下文；报告存 `gix notes`（`refs/notes/verify`，锚定 `<merge_commit>^2`）零污染文件树。
3. **不变量 3 · 确认·留痕与会计三分法**：开源研究阶段**严禁使用“实名签核”或“电子签名”**，统一称「**确认·留痕**」；双父合入遵循 `LuoYin` 冻结会计三分法（`Posting-Kind: entry` / `estimate-change` / `correction` 红字冲正永久留史且由 `ClinicalGatePolicy` 强制客观依据），透传校验后的 `X-Clinical-Encounter`，分离 `Occurred-At` 与 `Confirmed-At`。
4. **存储、插件、观察域与缓存**：纯 Rust 零网络 `gix` 驱动；完整轨迹存仓外 `jsonl`；专科只读源/Skill/MCP 统一按开放插件标准（`.claude-plugin/plugin.json` + `skills/` + `sources/` + `.mcp.json`）挂载，`sources/` 与 `.mcp.json` 写保护，多模态原图与 MCP 仅作观察参考绝不直通绿灯，`subagent` 受 `ToolAccess::ReadOnly` 双重隔离；严守 Prompt Cache 静态前缀律、派生摘要压缩，**严禁自动提炼野生临床记忆绕开 `main`**。
5. **工程形态与安全边界**：无头核心 + 纯 HTTP/SSE JSON API（`serve --port 0`）+ 轻量参考 CLI（不耦合前端构建链）；统一三大 LLM 协议（`openai-chat` / `openai-responses` / `anthropic-messages`）+ 离线 `mock`；评测严禁正则/关键词判分；严禁提交 `.env`、明文密钥、版权教材或真实患者 PHI/PII。
6. **内核反软规训 & 反过度工程刹车线**：
   - 安全红线全靠类型系统与确定性代码硬隔离；专科方法论与个人偏好仅归外置层（Plugin `SKILL.md` 与纯人写 `CLINICIAN.md`），绝不塞进内核或硬编码规则。
   - 保持极薄：不为假想恶意攻击者堆叠投机性防御层，只修真实故障与明确违背不变量的缺陷。

---

## 四、文档阅读顺序

1. **[`README.md`](README.md)** / **[`README.zh-CN.md`](README.zh-CN.md)** —— 项目定位、架构概览与快速上手。
2. **`AGENTS.zh-CN.md`（本文件）** / **[`AGENTS.md`](AGENTS.md)** —— 第一性原理、五条系统铁律与施工红线。
3. **[`INVARIANTS.zh-CN.md`](INVARIANTS.zh-CN.md)** / **[`INVARIANTS.md`](INVARIANTS.md)** —— 三条临床不变量、存储/插件/缓存地基与明确不抄清单。
4. **[`CONTRIBUTING.md`](CONTRIBUTING.md)** —— 贡献规范与 AGPL-3.0 / 商业双许可条款。
