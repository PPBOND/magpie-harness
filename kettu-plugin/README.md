# Magpie 的 Kettu 插件

把 Magpie 添加为 [Kettu](https://www.kettu.sh) 的智能体。它启动本机的 Arco Magpie Harness 0.6.0 或更高版本，连接你自己的 Magpie 网关。需要 Windows x64 和 Kettu 0.1.112 或更高版本。

## 使用

1. 从 [Releases](https://github.com/PPBOND/magpie-harness/releases) 下载 Windows ZIP，解压后用 PowerShell 7 运行 `./setup.ps1 Install`。默认目录里已有其他版本时，加上 `-InstallDir` 指定一个新目录。
2. 在 Kettu 的「市场 → 已安装」中添加 `https://github.com/PPBOND/magpie-harness/tree/main/kettu-plugin`，核对权限后安装。
3. 在插件页选择 `arco-magpie.exe`，填写网关地址和 API 密钥。请勿使用 Web 管理密钥。协议和模型可以不改。
4. 新建会话时选择 Magpie。

## 权限与数据

- 「添加智能体」让 Kettu 以你的权限启动所选程序，「随 Kettu 启动」用来在设置变化后更新智能体。插件自身不访问网络和文件。
- 密钥保存在 Kettu 的密钥库，只交给 Harness 进程。
- 每个网关地址和协议使用独立的数据目录 `%LOCALAPPDATA%\ArcoMagpie\profiles\kettu-…`，与 Arco 的会话分开。更换地址后，原有会话需要改回原地址才能继续。
- Kettu 中为 Magpie 开启的 MCP 服务器会在会话中生效，权限规则见 [Harness 说明](../README.md#mcp)。

## 开发

Kettu 的类型和测试桩没有发布到 npm。在 Kettu 会话里对本目录调用 `create_plugin`，会把它们写入 `node_modules/`，不会改动其他文件。之后运行 `node --test`。
