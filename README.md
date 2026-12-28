# Arco Magpie Harness

可选的 Windows x64 插件，通过 ACP v1 标准输入输出连接 Arco，支持 Magpie 的 Anthropic Messages、OpenAI Responses 和 Chat Completions 接口。运行时不需要 Pi、Node、Python 或独立数据库服务。

## 在本机使用

1. 如果 Arco 的「设置 → Harness」已有 Magpie，点安装图标即可。旧版可从 [Releases](https://github.com/PPBOND/magpie-harness/releases) 下载 Windows ZIP，解压后用 PowerShell 7 运行 `./setup.ps1 Install`。
2. 仅在没有内置入口时添加自定义 Harness。名称填 Magpie，ID 填 magpie，命令填安装脚本显示的绝对路径，参数填 `acp`。
3. 支持网关表单的 Arco 可在「设置 → 智能体 → Magpie」填写地址和网关 API 密钥，选择协议并保存。切换到另一台网关请重新输入密钥，并使用独立的数据目录。请勿使用 Web 管理密钥。旧客户端可通过环境变量设置 `MAGPIE_BASE_URL` 和 `MAGPIE_KEY_FILE`，后者指向项目外、仅本人可读的单行密钥文件，也可从外部继承 `MAGPIE_API_KEY`。
4. 自动模式按地址路径识别协议，根地址或 /v1 默认使用 Messages。插件用调用密钥从 /v1/models 读取可用模型和推理档位，按地址和密钥分别缓存 15 分钟。重启时自动更新过期缓存。刷新失败会保留上次的模型列表，没有缓存时使用 Opus 5.6 兼容默认值。可用 `--quota` 查询网关允许此密钥读取的额度窗口，输出不包含账号名或邮箱。
5. 在新会话输入 `/help` 做本地检查，发一条简短消息确认模型可用。支持列目录、读 UTF-8 文件、新建文件和精确替换一处文本。

## 文件权限

通过 Arco 权限选择器设置，按会话保存在本机。没有保存过权限的会话使用 Auto。运行中更改权限会取消当前轮。已开始的单次文件写入可能完成，后续排队操作停止。切换权限不会撤销已经完成的修改。

| 模式 | 可访问范围 | 写入 |
| --- | --- | --- |
| Read Only | 工作区内自动读取 | 禁止 |
| Auto | 工作区内自动读取 | 每次写入前请求批准 |
| Full Access | 当前系统用户可访问的本地文件，允许绝对路径和跨工作区相对路径 | 自动执行 |

Full Access 允许工具读取其他项目并将内容发送给网关，也允许直接修改文件。仅对可信会话开启。保留凭据路径、插件数据、设备路径和链接保护。文件检查不能替代操作系统沙箱。权限控制针对模型文件工具，会话、历史和显式记忆仍写入本机数据库。插件不提供提权或任意终端命令。

## 会话与记忆

- `/remember 本项目用 cargo test --locked` 保存一条项目记忆，完全相同的内容只存一次。每条不超过 1000 字符，每个项目含分隔符最多 6000 字符。项目以规范化工作目录划分，工作树之间隔离。
- `/memory` 列出当前项目的记忆，`/forget 1` 删除指定条目。已存在的对话和摘要不会跟着擦除。
- `/history 关键词` 在当前项目的已完成问答文本中本地检索，最多 12 条。不会自动把搜索结果发送给模型。三字符以上使用 FTS5 trigram 索引，短词做子串匹配。
- `/compact` 会消耗模型额度，保留最近一轮完整对话。自动压缩按上次成功轮次的用量判断，达到 80% 时根据大小保留最近一到三轮，达到 90% 时最多保留两轮。只有完整成功的摘要才会生效。自动摘要失败时使用完整历史继续请求。旧图片保留在历史里，摘要只记录占位说明。
- 记忆需要显式保存。后续同一项目的模型请求会带上这些记忆。不要记入密钥。历史、工具输出、图片和记忆以本机 SQLite 明文保存，默认在 `%LOCALAPPDATA%\ArcoMagpie`。每个账号应指定独立的 ARCO_MAGPIE_HOME 绝对路径。插件会阻止对同一个数据库切换网关地址。
- 中断时保留已有工具调用和结果，标注未执行或结果未知的步骤，不自动重放。已获准的写操作可能已经发生，重试前先检查工作区。原始历史独立于摘要保存。更换模型、记忆、权限或检查点后，后续请求自动排除前缀已失效的旧思考块。数据目录中包含 SQLite WAL，备份时应先关闭插件。

## 可选设置

支持用量面板的 Arco 会传入 `ARCO_MAGPIE_USAGE_DIR`。开启后插件按会话将时间、项目目录、模型和服务端报告的 Token 计数写入本机 JSONL，不写消息、工具内容、账号或密钥。没有计数的请求不作估算，不会补记以前的请求。

| 环境变量 | 用途 |
| --- | --- |
| MAGPIE_BASE_URL | 必填，使用 HTTPS 网关地址，可附 /v1、/v1/messages、/v1/responses 或 /v1/chat/completions。仅本机回环允许 HTTP |
| MAGPIE_PROTOCOL | auto、anthropic-messages、openai-responses 或 openai-completions |
| MAGPIE_MODELS | 用户允许的模型 ID，逗号分隔，第一项为默认 |
| MAGPIE_EFFORT | low、medium、high、xhigh、max，默认 high |
| MAGPIE_CONTEXT_WINDOW | 模型上下文窗口，默认 1000000。选其他模型时按实际容量设置 |
| MAGPIE_MAX_TOKENS | 单次输出上限，Opus 5.6 默认 128000，其他模型默认 16384。摘要最多 32768，按实际服务支持的长度调整 |
| MAGPIE_TIMINGS | 设置为 1 时在 stderr 输出 Messages 缓存读写量和大请求编码耗时、传输字节、状态和字典确认信息 |

## 卸载

等待工作结束，在 Arco 中移除 Magpie 自定义 Harness，关闭相关插件进程。安装版用原包运行 `./setup.ps1 Uninstall`。便携版可直接移除程序目录。卸载保留会话、记忆和外部密钥文件。重新添加时使用相同的 ID、网关、数据目录及项目路径。

## 范围

第一版不提供任意终端命令、外部 MCP、Skills、子智能体、Ultracode、旧 Pi 历史导入或后台记忆提取。会话附件支持 PNG、JPEG、GIF、WebP。开启工具审批并核实路径和具体改动。压缩字典仅用于减少请求传输量，无法降低 Claude 的推理耗时。此为本地构建的未签名程序。
