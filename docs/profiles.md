# Profiles

一個 Profile 有自己的 Workspace 清單、Claude Code 登入方式和 Claude 設定目錄。

- **Default** 沿用 `~/.claude/`，名稱固定，不能移除。
- 其他 Profile 使用 `~/.rusterm/profiles/<id>/claude/`。可以用 OAuth、API key，或兩者並存；兩者共用設定與歷史。
- 分頁記住建立時的登入方式。改預設值只影響新分頁。
- 每個分頁各自保存自己的 `claude_session_id`，重啟後在自己的 Profile 裡續接。
- `workspaces.json` 版本 2 保存所有 Profile。升級與降版見[升級到含 Profile 的版本](upgrading-to-profiles.md)。
- 每個 Profile 也可保存 `console`、`worker`、`reviewer`、`planner` 四個職位的預設代理、模型與強度，見 [profile-roles.md](profile-roles.md)。

## 限制

登入來源由 Profile 的 `claude` 啟動器檢查。在 Profile 分頁直接用完整路徑（或自訂 alias）執行另一份 `claude` 會繞過它。請用 `claude` 或 `"$RUSTERM_CLAUDE"`。

操作步驟見 [README](../README.md#個人和公司-claude-code-帳號)，畫面規格見 [design/profiles.md](../design/profiles.md)，控制介面的範圍見 [control-plane.md](control-plane.md#profile-scope)，檔案與 Keychain 細節見 [storage.md](storage.md)。
