# Preview 版本並存

> This doc has moved to [lifecycle-and-state.md](lifecycle-and-state.md#release-vs-preview-channel-isolation).

正式版與 Preview 可以同時安裝和執行。

| | 正式版 | Preview |
| --- | --- | --- |
| App | `~/Applications/Rusterm.app` | `~/Applications/Rusterm Preview.app` |
| Bundle ID | `com.faberline.rusterm` | `com.faberline.rusterm.preview` |
| CLI | `rusterm` | `rusterm-preview` |
| 資料 | `~/Library/Application Support/rusterm/` | `~/Library/Application Support/rusterm-preview/` |

控制 socket、`rustermd` 和 Rush 執行目錄各自分開。兩邊的 Default 都用 `~/.claude/`，所以不要在兩邊續接同一個 Claude 對話。

安裝與打包指令見 [README](../README.md#正式版測試版與本機-dmg)。
