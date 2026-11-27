# ComputeSDK provider 参与 benchmark 的官方资料研究

研究日期：2026-12-08。仅使用 ComputeSDK 官网、官方 GitHub 仓库文档及其运行配置；未采用第三方文章，也未把其他 provider 的源码或 PR 先例当作政策。本地行号对应 `boxlite-benchmarks` master `c211311c311cd7ad3f84d38e78b043ac3280d7fe`、`computesdk` 分支 `feat/boxlite-provider` 当前 `e7ac2e7d64ff972ed3bfccb87af714509855f698`；相关接入文档的关键文字已与官方上游 `computesdk/benchmarks` master、`computesdk/computesdk` main 核对。

## 结论先行

1. **Daily：有明确的“提供持续日测凭据”接入要求，但没有查到“provider 必须主动参加每一个 daily 场景”的逐项条款。** 官方 `CONTRIBUTING.md` 把 “Provide credentials for ongoing daily benchmarks” 列在 **Requirements** 下，接入后步骤也写明 “You provide API credentials for ongoing daily tests”。因此不能声称官方只要求周五测试；但该条的文字直接规范的是凭据与持续日测，并未逐一列出 DAX、 reliability 或其他场景。来源：`/Volumes/lexar790/coding/boxlite-benchmarks/CONTRIBUTING.md:15-28`；[官方上游 CONTRIBUTING](https://github.com/computesdk/benchmarks/blob/master/CONTRIBUTING.md#for-sandbox-providers)。

2. **Weekly / Friday：这是公开结果的基线流程，不是可据此推导出的“唯一必须/唯一获准场景”。** 官网称公开 benchmark 每周五运行，免费 provider 账号可用于 “just want the weekly runs”；schedule 页也称每周五发布公开结果。来源：[Daily benchmarks for providers](https://www.computesdk.com/for-providers)、[Schedule](https://www.computesdk.com/schedule)、[Benchmarks](https://www.computesdk.com/benchmarks)。

3. **DAX：没有查到单独名为“DAX 参与义务”的条款，但 DAX 明确属于当前 sandbox 公开与日测流程。** 方法论把 DAX 与 Burst TTI 并列为当前 sandbox benchmark families；公开仓库还列出 `sandbox-tti`、`sandbox-dax`、`sandbox-reliability`。所以“只同意 Burst TTI、DAX 可依据明文条款拒绝”没有官方依据。来源：[Methodology](https://www.computesdk.com/methodology)、`/Volumes/lexar790/coding/boxlite-benchmarks/README.md:62-65`。

4. **Stealth：未查到必须购买 Stealth 订阅的要求；它是按 category 收费的私密日测结果、日志、重跑等服务，可免费只看 weekly。** 但“不购买 Stealth”只意味着没有相应的私密结果与工具，**不等于 ComputeSDK 承诺不对该 provider 做日测**。来源：[Stealth benchmarks](https://www.computesdk.com/stealth-benchmarks)、[Daily benchmarks for providers](https://www.computesdk.com/for-providers)。

5. **没有官方公开条款赋予 provider“只参加 scheduled Friday public Burst TTI，并拒绝 DAX、daily、stealth 及其他场景”的单方面权利。** 免费 weekly 路径支持“只使用公开周测服务”，却没有把范围缩到 Burst TTI 单一场景；相反，provider 页面反复使用复数 “public benchmarks”，并写明 daily private runs 是 “your category's public benchmarks”。对适用官网自助服务条款的 Customer，条款还授予 ComputeSDK 更宽的测试与发布权，不能从 Friday 公开节奏推出拒绝其他测试的权利。来源：[Daily benchmarks for providers](https://www.computesdk.com/for-providers)、[Terms — Permission to Benchmark](https://www.computesdk.com/terms)。

## 一、明确条款或官方接入要求

### 1. Provider 接入要求明确提到 ongoing daily benchmarks

官方接入流程为：合并 provider PR、发布 npm package、加入 benchmarks、provider 提供持续日测 API 凭据；“Requirements” 再次明确列出持续日测凭据、可用集成、标准接口和生产可用性。它是目前查到的最直接参与要求。来源：`/Volumes/lexar790/coding/boxlite-benchmarks/CONTRIBUTING.md:9-28`。

这条要求**没有逐项列举** Burst TTI、DAX、reliability、stealth-only suites，也没有写“只要提供周五 Burst TTI 的凭据即可”。因此，严谨的表述是“持续日测凭据是明确接入要求”，而不是“文档逐字要求所有 provider 完成每一个已存在和未来的场景”。来源：`/Volumes/lexar790/coding/boxlite-benchmarks/CONTRIBUTING.md:15-28`。

### 2. Provider package 被接收与参与公开 benchmarks 是不同步骤

通用 `ADD-PROVIDER.md` 的 PR 清单要求代码、测试、README、docs、changeset 等；benchmark 标签和嵌入由 maintainer 在 provider 已被 benchmark 后添加，并未把某个具体 benchmark 场景列为 provider PR 的验收项。来源：`/Volumes/lexar790/coding/computesdk/ADD-PROVIDER.md:458-461`、`/Volumes/lexar790/coding/computesdk/ADD-PROVIDER.md:594-607`；[官方上游 ADD-PROVIDER](https://github.com/computesdk/computesdk/blob/main/ADD-PROVIDER.md)。

官方 provider 文档还直接写道：“Provider acceptance and participation in public benchmarks are separate steps.” 因此不能仅凭 adapter/package PR 被合并，就推导出 provider 已同意全部 benchmark，也不能反过来推导出它获得场景选择权。来源：`/Volumes/lexar790/coding/computesdk/docs/providers/lizard.md:148-156`。

### 3. Stealth 订阅与公开 weekly 是两种产品路径，不是强制购买关系

官网写明：Provider accounts 免费，“sign up if you just want the weekly runs”；Stealth 则按 category 收费，提供每日私密结果、日志、按需重跑、区域固定和发布前私密测试，并可取消订阅。由此可明确得出：**没有必须购买 Stealth 的公开要求**。来源：[Daily benchmarks for providers](https://www.computesdk.com/for-providers)、[Stealth benchmarks](https://www.computesdk.com/stealth-benchmarks)。

同一官网又把 daily private runs 描述为 “your category's public benchmarks”，并说 subscribers 每天获得这些私密结果。它描述的是结果访问与运营工具的订阅范围，并未承诺“未订阅就不运行日测”。来源：[Daily benchmarks for providers](https://www.computesdk.com/for-providers)。

### 4. 自助服务 Terms 的测试授权很宽，且未包含 Burst-TTI-only 例外

对适用该协议的 Cloud Service Customer，`Permission to Benchmark` 授予 Snelling, LLC 对 Customer 拥有、运营、提供或连接到 Cloud Service 的 “any and all” 产品、服务、API、SDK、基础设施和 compute offerings 做 benchmark、test、measure、evaluate 的权利；可使用 Customer 凭据，也可使用 Snelling 独立取得的账号，并可公开具名结果。该授权被写为 irrevocable、perpetual、worldwide、royalty-free。来源：[Terms — Permission to Benchmark](https://www.computesdk.com/terms)。

因此，**若该 Terms 对某 provider 适用，公开文字并不支持其单方面把授权限缩为“周五公开 Burst TTI”并拒绝其他测试**。但这项合同条款的适用对象是使用 Cloud Service 并接受协议的 Customer；仅凭某个开源 adapter 出现在仓库里，不能证明该主体已经接受此 Terms。若存在有效单独 Order Form，则以单独 Order Form 为准。来源：[Terms — 开头适用范围及 Permission to Benchmark](https://www.computesdk.com/terms)。

Terms 只提供两个相关但不同的协调机制：Customer 可书面传达 Non-Production Use 的 usage limits，Snelling 仅承诺合理努力遵守且费用责任仍归 Customer；需要不同条款者可另行谈 enterprise agreement。**两者都不是现成授予“Friday Burst-TTI-only”的条款，单独协议能否这样约定需看最终书面文本。** 来源：[Terms — Responsibility for Benchmark Charges、Modifications](https://www.computesdk.com/terms)。

## 二、实际流程与当前运行描述（不是参与权利或豁免条款）

- **Friday Burst TTI 确实存在：** 当前 public workflow 是周五 13:00 UTC，默认每 provider 100 iterations、100 concurrency。来源：`/Volumes/lexar790/coding/boxlite-benchmarks/.github/workflows/sandbox-tti-benchmarks.yml:11-13`、`/Volumes/lexar790/coding/boxlite-benchmarks/.github/workflows/sandbox-tti-benchmarks.yml:23-30`。
- **Friday 并非只有 Burst TTI：** DAX public workflow 也在周五，时间为 13:30 UTC；DAX 榜单同样显示下一次 public run 是 benchmark Friday。来源：`/Volumes/lexar790/coding/boxlite-benchmarks/.github/workflows/sandbox-dax-benchmarks.yml:14-16`、[DAX benchmark](https://www.computesdk.com/benchmarks/sandboxes/dax)。
- **Daily 当前默认包含多个 category/family：** daily workflow 每天 09:00 UTC，默认 `benchmark: all`，选项明确包括 `sandbox` 与 `dax` 等。该配置证明当前运行安排，不是 provider 的合同义务清单。来源：`/Volumes/lexar790/coding/boxlite-benchmarks/.github/workflows/daily-benchmarks.yml:5-24`。
- **Stealth 是私密运行与结果访问层：** 官网称 daily results 和 logs 对 provider 自己的 organization 私密，weekly standings 仍公开；仓库 README 也说明 stealth 目录决定 suite membership，平台控制结果可见性。来源：[Stealth benchmarks](https://www.computesdk.com/stealth-benchmarks)、`/Volumes/lexar790/coding/boxlite-benchmarks/README.md:84-100`。
- **其他 sandbox 测量不限于 TTI/DAX：** 官方 README 还列出 `sandbox-reliability`；reliability 官网描述为每分钟执行 create → workload → destroy 检查。这里证明“其他场景客观存在”，不是证明每个 provider 必须主动订阅或配合每一项。来源：`/Volumes/lexar790/coding/boxlite-benchmarks/README.md:62-65`、[Sandbox Provider Reliability](https://www.computesdk.com/benchmarks/sandboxes/reliability)。
- **统一测量原则不等于逐项授权条款：** 方法论称每个 benchmark 对 “every provider” 使用同一 workload，并自动按周期重复；最自然的理解是同一 suite 的受测 participants 使用相同流程，而不是额外创造 provider 必须加入所有 suites 的合同义务。来源：[Methodology](https://www.computesdk.com/methodology)。

## 三、官方公开资料未规定的事项

- 未找到允许 provider 在公开 sandbox 项目中勾选 **仅 Burst TTI**、排除 DAX/reliability 的自助选项或书面豁免规则；已查的接入要求、provider 页面、方法论和 Terms 均无此条文。来源：`/Volumes/lexar790/coding/boxlite-benchmarks/CONTRIBUTING.md:5-28`、`/Volumes/lexar790/coding/computesdk/ADD-PROVIDER.md:594-607`、[Daily benchmarks for providers](https://www.computesdk.com/for-providers)、[Terms](https://www.computesdk.com/terms)。
- 未找到“拒绝提供 daily credentials 后仍可保留 Friday public Burst TTI 资格”的规定，也未找到这种拒绝不影响 package 收录、榜单收录或 Router 收录的保证。来源：`/Volumes/lexar790/coding/boxlite-benchmarks/CONTRIBUTING.md:15-28`。
- 未找到“Stealth 未订阅即不得对该 provider 日测”的承诺；官网只明确私密结果、日志和重跑等订阅权益。来源：[Stealth benchmarks](https://www.computesdk.com/stealth-benchmarks)、[Daily benchmarks for providers](https://www.computesdk.com/for-providers)。
- 未找到按 suite 逐项拒绝 stealth-only/new benchmarks 的公开规则。官网仅说 subscriber 可在新 benchmark 公开前获得 early access，并未写 provider 有逐项 veto/opt-out 权。来源：[Daily benchmarks for providers](https://www.computesdk.com/for-providers)。
- 未找到公开文档保证可仅通过书面 usage limit 实现“Friday Burst-TTI-only”；Terms 只承诺合理努力遵守书面用量限制，并保留费用责任，未把它定义为场景选择或退出机制。来源：[Terms — Responsibility for Benchmark Charges](https://www.computesdk.com/terms)。

## 可直接使用的准确表述

> ComputeSDK 官方接入文档明确要求 provider 提供用于持续 daily benchmarks 的 API 凭据。公开结果按周五发布，免费 provider 可以只使用 weekly 公开结果服务；Stealth 是可选付费的私密日测结果与工具订阅，而非已公开的强制购买要求。不过，官方资料没有赋予 provider 只参加 Friday public Burst TTI 并拒绝 DAX、daily 或其他场景的单方面权利。若官网自助 Terms 适用，其 benchmark 授权反而覆盖更广。要取得 Burst-TTI-only 的确定边界，需要单独书面协议；公开资料本身不足以承诺这种安排。

以上结论对应：[接入要求](https://github.com/computesdk/benchmarks/blob/master/CONTRIBUTING.md#for-sandbox-providers)、[provider 产品与日测说明](https://www.computesdk.com/for-providers)、[Stealth 说明](https://www.computesdk.com/stealth-benchmarks)、[Terms](https://www.computesdk.com/terms)。
