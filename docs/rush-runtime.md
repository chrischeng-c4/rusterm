# rush 執行期目錄：位置、修復與退回

分頁的 shell 是 `rush` 時，rusterm 在啟動分頁前準備好 rush 的執行期目錄，再注入指向它的環境變數。執行中的工作依賴這些檔案，所以它們不能放在 `/tmp`（重開機會清空，macOS 也可能在開機期間刪除舊檔）。

## 位置

| 內容 | 路徑 |
|---|---|
| `shims/`（`rush-agent`、`rush`、`sh`、`bash`、`zsh`，指向目前的 `rush`） | `~/.rusterm/rush/shims` |
| `bin/`（App 內附 rush 的穩定副本，分頁與 daemon 執行的程式；見 [bundled-rush.md](bundled-rush.md)） | `~/.rusterm/rush/bin` |
| `rush --daemon` 目錄（`rpc.sock`、`rpc.fifo`、`daemon.lock`、`state/` 等） | `~/Library/Application Support/rusterm/rush` |

表中的 `rusterm` 是通道名稱。Rusterm Preview 使用 `~/.rusterm-preview/rush` 與 `~/Library/Application Support/rusterm-preview/rush`，兩個通道不共用任何一個。資料夾權限都是 `0700`。

### 為什麼程式在家目錄、資料在 Application Support（#456）

agent 的 sandbox 可以禁止讀 `~/Library/Application Support`（`agy` 1.6.x 在 macOS 預設如此），此時那裡的任何檔案都不能執行：分頁的每個指令都得到 `execvp() … Operation not permitted`。用自造的 `sandbox-exec` 規則實測：

- 被執行的檔案在禁讀資料夾裡：不能執行。
- 連結在禁讀資料夾裡、目標在外面：一樣不能執行。所以 shims 與副本要一起搬。
- shims 與副本在外面、整個 daemon 目錄禁讀：`rush` 照常執行指令。所以 socket 與資料不用搬。

選 `~/.<通道>/rush`，因為它在 `~/Library` 與 `/tmp` 之外、路徑短，Rusterm 本來就用 `~/.<通道>` 放 profile，長 socket 路徑時也用同一個資料夾。`~/.local/share/<通道>` 較深，也要多一個不屬於 Rusterm 的上層資料夾。

macOS 的 Unix socket 路徑上限是 104 bytes（含結尾的 NUL）。`<daemon 目錄>/rpc.sock` 超過上限時（家目錄路徑很長），daemon 目錄改用 `~/.rusterm/rush`。`rush --daemon` 只有一個 `--dir`，所以 socket 不能單獨搬走。

路徑含空格。Claude Code 會替 `CLAUDE_CODE_SHELL_PREFIX` 加引號（Bash tool 與 hooks 都實測過）；自己寫的腳本引用 `$RUSH_SHIM_DIR`、`$RUSH_DAEMON_DIR` 時要加雙引號。

### 各 agent 的 sandbox

| Agent | 依據 | 讀取範圍 |
|---|---|---|
| `agy` | 實測（1.6.5，2026-12-30） | 不只禁讀 `~/Library/Application Support`，也沒有放行 `~/.<通道>/rush`；兩邊都需要使用者的 `read_file` 規則，否則 sandbox 拒絕執行 shim。 |
| Claude Code | [官方文件](https://code.claude.com/docs/en/sandboxing) | 預設可讀家目錄，可以用 deny 規則禁讀指定路徑。Application Support 與 `~/.rusterm` 沒有提到。 |
| Codex | [官方文件](https://learn.chatgpt.com/docs/permissions) | 可以把指定路徑設為 `deny`。預設能讀什麼沒有說明。 |

Claude Code 與 Codex 的行為都沒有實測。

使用者若另外設定禁讀整個家目錄的規則，這裡的 shims 也一樣不能執行。

### `agy` 沒有規則時略過 Rush（#456）

實測（`agy` 1.6.5，`--no-server --sandbox -p`，2026-12-30）：只把 shims 移到 `~/.<通道>/rush` 還不夠；沒有讀取規則時，每個指令都以 exit 71 失敗（只改 `SHELL=/bin/zsh` 也一樣，因為 `agy` 從 `PATH` 找 `zsh`）。

當 Rusterm 透過 `wt exec`（`rusterm wt new --agent agy`、`rusterm tab open --agent agy`）啟動 `agy` 時，若使用者的 `~/.gemini/antigravity-cli/settings.json` 沒有放行讀取 shims 與其背後的 `bin` 目錄（且無法確定 sandbox 已關閉），Rusterm 會**只對這一個 `agy` 程序**從 `PATH` 移除 shim 目錄，若 `SHELL` 指進 shim 目錄則改回真實 shell。不會寫入任何 `agy` 設定。

- **失去的保護**：沒有這兩條規則時，`agy` 的指令不經過 Rush，因此 Rush 的刪除防護（deletion guard）與精簡輸出（short output）不會套用在該 `agy` 裡。
- **保留 Rush 的規則**（以虛構家目錄為例，加入 `~/.gemini/antigravity-cli/settings.json` 的 `permissions.allow`）：
  ```json
  "read_file(/Users/alice/.rusterm/rush/shims)",
  "read_file(/Users/alice/.rusterm/rush/bin)"
  ```
- **已開啟的分頁保留啟動時的設定**：加規則後要重新開分頁才會生效。
- **使用者自己輸入的 `agy` 尚未涵蓋**：在 shell 裡直接打 `agy` 或續接對話，要由 Rush 另外處理。

### 舊資料夾

0.9.2 以前的版本把 `shims/` 與 `bin/` 放在 `~/Library/Application Support/<通道>/rush`。那些版本開的分頁，環境變數仍指向舊資料夾：

- 舊資料夾保留，Rusterm 不刪除其中任何檔案。`shims/` 存在時，和新的一起指向目前的 `rush`；不存在時不建立。
- 舊版本再次啟動時照舊使用舊資料夾，不會改到新資料夾的檔案。
- 限制：退回帶另一個 rush commit 的舊版、再回到新版時，新資料夾的 `rush.previous` 可能指向過時的版本（`bin/current` 已經在，不再參考舊資料夾），面板顯示 Restart required。舊 daemon 照常工作；處理方式見 [bundled-rush.md](bundled-rush.md#daemon-換版)。
- 這些分頁照常工作，但在禁讀 Application Support 的 sandbox 裡仍然不能執行指令：**要重新開啟分頁**。
- shim 資料夾由 `rustermd` 決定。更新後仍在執行的舊 `rustermd`（「Restart Rusterm」只換視窗）開的**新分頁也用舊資料夾**：要 ⌘Q「全部停止並離開」一次，讓新版的 `rustermd` 啟動。
- 新位置第一次建立副本時，`bin/current` 先指向舊 `bin/` 的目前副本，讓 `rush.previous` 指到 daemon 正在執行的版本（見 [bundled-rush.md](bundled-rush.md)）。
- 舊資料夾的 `shims/` 與 `bin/` 可以在沒有任何 0.9.2 以前開的分頁、也不再回到舊版本之後手動刪除。新版的 `rush.previous` 可能仍指向舊 `bin/`，所以要等下一次 rush 換版之後。同一資料夾裡 daemon 的其他檔案不能刪。

### 新資料夾不能用時

`~/.<通道>`、其中的 `rush` 或 `shims` 是檔案、連結，或屬於別的使用者時，Rusterm 照舊使用舊資料夾（`~/Library/Application Support/<通道>/rush`），分頁仍有 shims。Settings 的「Rush daemon」那一列改顯示原因，例如 `Old shim folder · ~/.rusterm is a link`。這時在禁讀 Application Support 的 sandbox 裡不能執行指令。`rustermd` 在啟動時決定一次，改正後要重新啟動它。

## 檢查與修復

- 每次啟動或恢復使用 `rush` 的分頁前：shim 不存在、或指向別的執行檔時重新建立（以 rename 原子替換，執行中的分頁不會看到缺檔）；daemon 沒有回應時重新啟動。
- 分頁開著時，每 2 秒做同一個檢查，所以目錄被刪掉後，不必開新分頁或重開 rusterm 就會回來。
- 版本協調（見 [rush-upgrade.md](rush-upgrade.md)）正在交接 daemon 時，檢查只修 shim，不另外啟動 daemon。
- `rush` 換了安裝路徑時，下一次啟動分頁才會改指向新的路徑。

## 退回

shims 建不起來時（例如目錄不可寫，或 `rush` 不是可執行檔），分頁照常啟動，但不注入 `CLAUDE_CODE_SHELL_PREFIX`、`RUSH_SHIM_DIR`、`RUSH_DAEMON_DIR` 與 shim 的 `PATH` 項目，從外層環境繼承到的 rusterm shim 設定也會移除。原因寫到 rusterm 的 stderr（`rusterm: rush shims unavailable: …`）。畫面上沒有額外提示。

## 舊分頁

舊版 Hangar 在這個變更之前啟動的分頁仍使用舊的 `/tmp/hangar-rush-<uid>`，要重新啟動分頁才會換到新位置。

## daemon 的永久狀態

`rush` 只把 `/tmp/hangar-rush-<uid>` 認成舊版 Hangar 的 runtime，並把它的狀態存在 `~/Library/Application Support/Rush/hangar`。新位置的 daemon 把累計值與歷史存在 `<daemon 目錄>/state`，不會讀舊位置的狀態，所以 Gate 上限與統計從新位置第一次啟動開始累計。
