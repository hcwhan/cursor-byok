# 升级说明：移除 BYOK Workspace Symbols 与本地检索缓存

BYOK 已移除代码检索优化、内置 `SemanticSearch` 工具和 BYOK Workspace Symbols 扩展。升级本身不需要手动改配置；下面两步处理旧版本留在编辑器和其它工作区主机上的内容。

## 1. 手动卸载已安装的扩展

应用不会自动卸载 Cursor 或 Grok Build 里已安装的扩展。

1. 在本地 Cursor 或 Grok Build 窗口打开 **Extensions / 扩展** 视图，搜索 `BYOK Workspace Symbols`（扩展 ID：`cursor-byok.byok-workspace-symbols`），选择 **Uninstall / 卸载**，然后重载窗口。
2. 对每个曾安装它的远程工作区窗口重复：连接到对应的 SSH 远端、WSL 环境、Dev Container、远程隧道或其它工作区环境，在它的已安装扩展列表里卸载同一个扩展，再重载该窗口。每个安装过的工作区副本也要卸载。
3. 之前另存的 `byok-workspace-symbols-*.vsix` 文件不再需要，可自行删除。

## 2. 清理检索缓存

请先完成第 1 节并重载窗口，再清理缓存。只要旧扩展仍安装在某个工作区并在使用，且没有用绝对路径 `SEMBLE_CACHE_LOCATION` 重定向缓存，它就会重新生成该工作区的 `~/.cursor-byok-v3/cache/semble`。

桌面端或独立 `cursor-server` 下一次启动时会自动删除其运行主机上当前用户的 `~/.cursor-byok-v3/semantic`、`~/.cursor-byok-v3/cache/semantic`、`~/.cursor-byok-v3/cache/semble`，以及旧的 `semantic_search_enabled` 设置。启动清理只作用于该服务运行主机上当前用户的数据目录，不会连接或清理其他远程工作区主机。对话、检查点、规则、WebSearch 缓存和其它 BYOK 设置保持不变。

请在每个用过内置 `SemanticSearch`、BYOK Workspace Symbols 扩展或 `semantic-…` 服务的远程工作区主机 shell 中执行（SSH 远端、WSL、Dev Container、远程隧道等都包括在内）：

```sh
rm -rf -- "$HOME/.cursor-byok-v3/semantic" "$HOME/.cursor-byok-v3/cache/semantic" "$HOME/.cursor-byok-v3/cache/semble"
```

Windows 远程工作区请在对应的用户目录下删除 `%USERPROFILE%\.cursor-byok-v3\semantic`、`%USERPROFILE%\.cursor-byok-v3\cache\semantic` 和 `%USERPROFILE%\.cursor-byok-v3\cache\semble`，不存在则跳过。`cache/semantic` 存放旧版下载的 VSIX 与校验旁文件；普通 SSH 工作区主机可能没有这个目录，不存在时跳过即可。

如果在本机或任意工作区主机上为 `byok-semantic` 设置过绝对路径的 `SEMBLE_CACHE_LOCATION`，旧扩展或手动运行该 CLI 时写入的模型和索引会落在该目录；请手动删除该路径下对应的缓存。内置 `SemanticSearch` 始终使用其 `~/.cursor-byok-v3/cache/semble`，不受此变量影响。`~/.cursor-byok-v3` 的其它内容保持不变。

---

# Upgrade note: removing BYOK Workspace Symbols and local search caches

BYOK no longer includes code search optimization, the built-in `SemanticSearch` tool, or the BYOK Workspace Symbols extension. Upgrading needs no manual configuration change. The steps below cover what older versions left in the editor and on other workspace hosts.

## 1. Manually uninstall the extension

The application does not uninstall extensions from Cursor or Grok Build.

1. In a local Cursor or Grok Build window, open **Extensions**, search for `BYOK Workspace Symbols` (extension ID `cursor-byok.byok-workspace-symbols`), choose **Uninstall**, then reload the window.
2. Repeat for every remote workspace window where it was installed: connect to the corresponding SSH host, WSL environment, Dev Container, remote tunnel, or other workspace environment, uninstall the same extension from its installed extensions list, then reload. Uninstall every workspace copy as well.
3. Previously saved `byok-workspace-symbols-*.vsix` files are no longer needed and can be deleted.

## 2. Clean search caches

Finish section 1 and reload the window before cleaning caches. While the old extension remains installed and is used in a workspace, it will recreate that workspace's `~/.cursor-byok-v3/cache/semble` unless an absolute-path `SEMBLE_CACHE_LOCATION` redirected its cache.

On its next start, the desktop app or standalone `cursor-server` removes the current user's `~/.cursor-byok-v3/semantic`, `~/.cursor-byok-v3/cache/semantic`, and `~/.cursor-byok-v3/cache/semble` directories on the host where it runs, plus the old `semantic_search_enabled` setting. Startup cleanup only covers the running service user's data directory and never connects to or cleans other remote workspace hosts. Conversations, checkpoints, rules, the WebSearch cache, and other BYOK settings stay untouched.

On every remote workspace host where the built-in `SemanticSearch`, the BYOK Workspace Symbols extension, or the `semantic-…` service was used, run this in its shell (SSH hosts, WSL, Dev Containers, remote tunnels, and other environments are all included):

```sh
rm -rf -- "$HOME/.cursor-byok-v3/semantic" "$HOME/.cursor-byok-v3/cache/semantic" "$HOME/.cursor-byok-v3/cache/semble"
```

For a Windows remote workspace, delete `%USERPROFILE%\.cursor-byok-v3\semantic`, `%USERPROFILE%\.cursor-byok-v3\cache\semantic`, and `%USERPROFILE%\.cursor-byok-v3\cache\semble` under the corresponding user profile; skip any that do not exist. `cache/semantic` holds VSIX downloads and checksum sidecars from the old version; a typical SSH workspace host may not have this directory, so it can be skipped when absent.

If you set `SEMBLE_CACHE_LOCATION` to an absolute path for `byok-semantic` on the local machine or any workspace host, the old extension or manually run CLI wrote its models and indexes under that path; delete that cache manually. The built-in `SemanticSearch` pinned its cache to `~/.cursor-byok-v3/cache/semble` and was not redirected by this variable. Leave the other contents of `~/.cursor-byok-v3` alone.
