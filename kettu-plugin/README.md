# Magpie 的 Kettu 插件

把 Magpie 添加为 [Kettu](https://www.kettu.sh) 的智能体。它启动本机的 Arco Magpie Harness 0.6.0 或更高版本，连接你自己的 Magpie 网关。需要 Windows x64 和 Kettu 0.1.112 或更高版本。

## 使用

1. 在 Kettu 的「市场 → 已安装」中添加 `https://github.com/PPBOND/magpie-harness/tree/main/kettu-plugin`，核对权限后安装。
2. 填写网关地址和模型调用 API 密钥，保留「自定义程序」为空。请勿使用 Web 管理密钥。协议和模型默认自动识别。
3. 新建会话时选择 Magpie。

自动安装需要 PowerShell 7（`pwsh.exe`）。插件先检查 `%LOCALAPPDATA%\Programs\ArcoMagpie\arco-magpie.exe`，再检查 PATH。插件内置 v0.6.0 和 v0.6.1 官方程序的 SHA-256，可以离线识别这两个版本。其他版本需要与 GitHub 最新稳定版的摘要一致。缺少程序时，插件从 [GitHub Releases](https://github.com/PPBOND/magpie-harness/releases/latest) 下载 Windows x64 程序，核对文件大小和 SHA-256 后安装到默认目录。

如果 Kettu 无法识别 Microsoft Store 的 PowerShell 7 执行别名，插件会尝试用 PATH 中的 Node.js 启动商店版 PowerShell 7。没有 Node.js 时也可以手动选择程序。

插件不会自动覆盖已有程序。若默认目录的文件无法验证，或你使用的是自编译版本，请在「自定义程序」中选择可信的 `arco-magpie.exe`。手动选择优先，跳过自动查找和下载。卸载插件不会删除 Arco 共用的程序或历史。

## 权限与数据

- 「添加智能体」让 Kettu 启动所选程序，「随 Kettu 启动」用来在设置变化后更新智能体。「运行程序」用于启动 PowerShell 7，检查本机程序并按需从 GitHub 安装。安装脚本不接收网关地址和密钥。
- 密钥保存在 Kettu 的密钥库，只交给 Harness 进程。
- 每个网关地址和协议使用独立的数据目录 `%LOCALAPPDATA%\ArcoMagpie\profiles\kettu-…`，与 Arco 的会话分开。更换地址后，原有会话需要改回原地址才能继续。
- Kettu 中为 Magpie 开启的 MCP 服务器会在会话中生效，权限规则见 [Harness 说明](../README.md#mcp)。
- 支持 Magpie 扩展的新版本 Kettu 可在新建页读取各模型的推理档位，并使用历史回退、文件恢复、侧问和上下文报告。能力来自程序握手，旧程序仍显示其实际能力。
- Kettu 传入的额外工作目录只对当前会话的原生文件工具开放。上下文分类是按实际请求内容分配的估算。额度和金额取自网关，网关没有返回金额时不显示为零。

## 开发

Kettu 的类型和测试桩没有发布到 npm。在 Kettu 会话里对本目录调用 `create_plugin`，会把它们写入 `node_modules/`，不会改动其他文件。之后运行 `node --test`。
