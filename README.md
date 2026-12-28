# Arco Magpie Harness

可选的 Windows x64 插件，通过 ACP v1 标准输入输出连接 Arco，使用 Anthropic Rust SDK 向 Magpie 的 /v1/messages 发送请求。运行时不需要 Pi、Node、Python 或独立数据库服务。

## 在本机使用

1. 如果 Arco 的「设置 → Harness」已有 Magpie，点安装图标即可。旧版可从 [Releases](https://github.com/PPBOND/magpie-harness/releases) 下载 Windows ZIP，解压后用 PowerShell 7 运行 `./setup.ps1 Install`。
2. 仅在没有内置入口时添加自定义 Harness。名称填 Magpie，ID 填 magpie，命令填安装脚本显示的绝对路径，参数填 `acp`。
3. 在 Harness 的环境变量中填 `MAGPIE_KEY_FILE=C:\私有目录\magpie.key`，改成你自己的绝对路径。文件应在项目目录以外，内容为单行的 **网关 API Key**，权限仅给本人。不要使用 Web 管理密钥，也不要把密钥填到命令行或聊天里。进程也支持从外部继承 MAGPIE_API_KEY。优先使用文件。
4. 同时设置 `MAGPIE_BASE_URL=https://gateway.example.com`，换成自己的网关地址，省略 /v1。若客户端没有环境变量编辑入口，在启动 Arco 前设置这两个用户环境变量。默认模型为 `claude/claude-opus-5-6`，推理级别 high。新建会话后可选 max。插件只对 Opus 5.6 输出推理档位选项。
5. 在新会话输入 `/help` 做本地检查，发一条简短消息确认模型可用。正常工作时 Claude 可以请求列目录、读 UTF-8 文件、创建文件或精确替换一处文本。所有本地工具都要等待客户端授权，拒绝和取消不执行。仅对可信工作区使用，文件检查不能替代操作系统沙箱。

## 会话与记忆

- `/remember 本项目用 cargo test --locked` 保存一条项目记忆，完全相同的内容只存一次。每条不超过 1000 字符，每个项目含分隔符最多 6000 字符。项目以规范化工作目录划分，工作树之间隔离。
- `/memory` 列出当前项目的记忆，`/forget 1` 删除指定条目。已存在的对话和摘要不会跟着擦除。
- `/history 关键词` 在当前项目的已完成问答文本中本地检索，最多 12 条。不会自动把搜索结果发送给模型。三字符以上使用 FTS5 trigram 索引，短词做子串匹配。
- `/compact` 会花费模型额度，保留最近一轮完整对话。自动压缩在新一轮开始时按上一次报告的上下文用量判断，达到 80% 且有超过三轮完整历史时生成检查点，保留最近三轮。只有完整成功的摘要会生效。图片保留在本地历史，旧图片在摘要请求中用占位说明代替。需要精确复核旧图时请重新附图。
- 记忆需要显式保存。后续同一项目的模型请求会带上这些记忆。不要记入密钥。历史、工具输出、图片和记忆以本机 SQLite 明文保存，默认在 `%LOCALAPPDATA%\ArcoMagpie`。每个账号应指定独立的 ARCO_MAGPIE_HOME 绝对路径。插件会阻止对同一个数据库切换网关地址。
- 中断、失败和结果不明的请求保留状态，不自动重放。已获准的写操作可能已经发生，重试前先检查工作区。原始成功历史独立于摘要保存，无自动清除。数据目录中包含 SQLite WAL，备份时应先关闭插件。

## 可选设置

| 环境变量 | 用途 |
| --- | --- |
| MAGPIE_BASE_URL | 必填，使用不带路径的 HTTPS 网关地址。仅本机回环允许 HTTP |
| MAGPIE_MODELS | 用户允许的模型 ID，逗号分隔，第一项为默认 |
| MAGPIE_EFFORT | low、medium、high、xhigh、max，默认 high |
| MAGPIE_CONTEXT_WINDOW | 模型上下文窗口，默认 1000000。选其他模型时按实际容量设置 |
| MAGPIE_TIMINGS | 设置为 1 时在 stderr 输出大请求编码耗时、原始及传输字节、状态和字典确认信息 |

## 卸载

等待工作结束，在 Arco 中移除 Magpie 自定义 Harness，关闭相关插件进程。安装版用原包运行 `./setup.ps1 Uninstall`。便携版可直接移除程序目录。卸载保留会话、记忆和外部密钥文件。重新添加时使用相同的 ID、网关、数据目录及项目路径。

## 范围

第一版不提供任意终端命令、外部 MCP、Skills、子智能体、Ultracode、旧 Pi 历史导入或后台记忆提取。会话附件支持 PNG、JPEG、GIF、WebP。开启工具审批并核实路径和具体改动。压缩字典仅用于减少请求传输量，无法降低 Claude 的推理耗时。此为本地构建的未签名程序。
