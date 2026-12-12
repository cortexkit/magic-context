# Magic Context · fork: 会话工作线（Session Worklines）

> 这是 [`cortexkit/magic-context`](https://github.com/cortexkit/magic-context) 的 fork，在上游基础上加了**会话工作线**：同一个项目下的多个会话，可以各占一条工作线、各带一套自己的记忆分类、互相看不见对方的记忆。改动已向上游提 PR：[#1114](https://github.com/cortexkit/magic-context/pull/1114)。
>
> 上游的全部功能（无界上下文、史官压缩、梦者整理、跨会话/跨宿主记忆、`ctx_search` / `ctx_expand` / `ctx_note`）原样保留。本文只讲清 fork 多出来的东西，其它细节见上游 [README](https://github.com/cortexkit/magic-context#readme) 与 [文档](https://docs.cortexkit.io/magic-context)。

---

## 为什么要有工作线

一个项目目录下经常同时跑着几件互不相干的事：一个工具、一次重写、一个实验。它们共用一个记忆库，于是 A 会话写进记忆的东西，下一轮会被灌进 B 会话的上下文——串味。

以前唯一的解法是给每件事单开一个项目目录。但很多事本来就该放在一起，拆目录反而把代码挪散了。

工作线解决这个：**项目还是一个，记忆按线分开。**

## 一句话怎么用

```text
会话 A：ctx_workline(action="apply", name="前端", categories=["ROUTES","UI","PORTS","STYLE","TESTS"])
会话 B：ctx_workline(action="apply", name="推理服务", categories=["ENGINE","QUANT","GPU","BENCH","SERVER"])
```

从此 A 只看到「前端」线的记忆 + 共享记忆，B 只看到「推理服务」线的 + 共享的。各自还可以用自己起的 5 个分类名写记忆。不绑线的会话按老行为，看到全部。

## 它做了什么

| 能力 | 说明 |
|---|---|
| **按会话隔离** | 绑了线的会话，在 `<project-memory>` 注入、`ctx_search`、`ctx_memory update` 三条路径上都只看到本线记忆 + 共享记忆；别线的记忆连 id 都不会泄露。 |
| **自定义分类** | 每条线自带 5 个分类名（`UPPER_SNAKE_CASE`），绑线会话写记忆时可以用它们，也可以继续用默认 5 类。分类名在 `apply` 时就校验，不会出现「线建好了但记忆写不进去」。 |
| **带附注的可见性** | 绑线会话每轮收到 `<memory-workline>` 附注：我在哪条线、本线有哪些分类、多少条别线记忆被隐藏。板子看着空时不会误以为记忆丢了。 |
| **归属不用迁移数据库** | 记忆归哪条线是推导出来的（见下），不改 SQLite schema，和上游合并零冲突。 |
| **两个宿主行为一致** | Pi 与 OpenCode 都注册 `ctx_workline`，写入分类校验、按 id 改写的归属检查、梦者合并继承归属、跨进程缓存失效，两边规则相同。 |
| **梦者整理不丢归属** | 梦者把几条同线记忆合并成一条时，结果仍然归那条线，不会合并后变成共享。 |

## 记忆归哪条线

按优先级：

1. **显式 claim**：用 `ctx_workline claim` 把某条记忆指定给某条线，最高优先。
2. **写入时记录的作者线**：会话绑着「前端」线时写的记忆，永久记为「前端」线所有——之后这个会话换线或解绑，记忆**留在原线**，不会变成共享。
3. **作者当前绑定的线**：兜底，只对机制上线前写的旧记忆生效。
4. **共享**：以上都不是，所有会话都看得见。

## 工作线按什么绑定

**按宿主的项目身份**，也就是记忆行里 `project_path` 那个字段（Pi 是 `dir:<hash>` / `git:<commit>`，OpenCode 是项目路径）。所以：

- 工作线和记忆永远用同一个 key，不存在「线在 A 处、记忆在 B 处」的错位。
- Pi 的规则：git 仓库里任何子目录开会话都是同一个项目身份；**普通文件夹则每个目录各算一个项目**。所以用工作线时在项目根目录开会话，用线区分工作，不要钻进子目录开会话写记忆。

这个规则带来的几个后果：

- 同一个 git 仓库的多个 worktree 共享身份，所以共享工作线——在一个 worktree 里建的线，其它 worktree 里也能 join。
- 同一个仓库的两个 clone 也共享身份；但 `context.db` 是按用户存的，两个 clone 各有各的库，线不会互相干扰。
- git 历史被改写（根提交变了）会换身份，原来的线就找不到了，需要重新 apply。
- Pi 和 OpenCode 对同一个项目算出的 key **不一样**（Pi 是 ，OpenCode 是项目路径），所以同一个项目从两个宿主用时，工作线各管各的，不互通。
- 从旧版（按工作目录存线）升级后，旧的线条目留在文件里但不再被 Pi 匹配；`ctx_workline list` 会提示，重新 apply 即可。

## `ctx_workline` 工具

| action | 做什么 |
|---|---|
| `apply` | 新建一条线（名字 + 5 个分类名）并把本会话绑上去 |
| `join` | 把本会话绑到已有的线 |
| `leave` | 解绑；本会话重新看到项目的全部记忆 |
| `list` | 列出本项目的线、各自的分类、已认领的记忆数、本会话在哪条 |
| `claim` | 把指定 id 的记忆划到本会话所在的线（一次多条，任何一个 id 不存在或已归档则整单拒绝） |
| `release` | 撤回本线的 claim，记忆回到共享（只能撤自己线上的 claim） |

每次调用都要传 `name`、`categories`、`ids`；不适用的传空字符串 / 空数组。

### 对 `ctx_memory` 的影响

- 主会话的 `ctx_memory` 动作面收窄为 **`write` / `update`**。`archive` / `merge` / `get` 这些整理动作只留给梦者。
- 绑线会话写记忆时可用「默认 5 类 ∪ 本线 5 类」；未绑线会话只能用默认 5 类，传别的会被拒绝并列出可用项。
- 绑线会话不能按 id 改写别线的记忆。

## 存储与安全

- 工作线定义存在 `~/.local/share/cortexkit/magic-context/worklines.json`，与 `context.db` 同目录，按项目身份分 key。
- 写盘走「临时文件 + rename」，并用 compare-and-swap：两个进程同时改线时，后写的会基于最新文件重做，不会覆盖对方。
- 文件读不出来时：读路径当作没有线（会话照常工作），写路径拒绝并报错——**绝不会用一份坏文件覆盖掉所有项目的线**。
- 被拒绝的变更不落盘：从无关项目 join 失败，不会留下空项目条目。

## 已知边界

- 梦者的 **curate**（去重 / 归档低价值条目）轮转只覆盖默认 5 类；自定义分类的记忆不参与自动整理。
- 绑定存在 `worklines.json` 里，会话结束不会自动解绑；删会话文件不会清掉绑定。
- 本 fork 没有改动笔记（`ctx_note`）和用户记忆系统；绑线会话写的笔记对同项目其它线可见。
- 梦者的回顾学习（retrospective）记在梦者名下，不跟随它学习的那条线。

## 安装（Pi）

```bash
# 在 fork 仓库里构建
bun install
bun run build            # 产物在 packages/pi-plugin/dist
# 把 dist 整目录替换到 Pi 的插件目录
#   ~/.pi/agent/npm/node_modules/@cortexkit/pi-magic-context/dist
```

Pi 启动时加载的仍是 `@cortexkit/pi-magic-context` 这个包名，替换 dist 即生效；改完要重启会话。

## 开发

与上游相同：

```sh
bun install
bun run build
bun run typecheck
bun test
bun run lint
```

工作线核心逻辑在 `packages/plugin/src/features/magic-context/session-worklines.ts`；工具工厂在 `packages/plugin/src/tools/ctx-workline/`；Pi 侧薄包装在 `packages/pi-plugin/src/tools/ctx-workline.ts`；注入过滤在 `packages/pi-plugin/src/inject-compartments-pi.ts`。

## License

MIT，与上游一致。
