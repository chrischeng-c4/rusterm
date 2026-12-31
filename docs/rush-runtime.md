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

agent 的 sandbox 可以禁止讀 `~/Library/Application Support`（`agy` 1.6.x 在 macOS 預設如此），此時那裡的任何檔案都不能執行：需要透過該受拒 shell 的命令會得到 `execvp() … Operation not permitted`。用自造的 `sandbox-exec` 規則實測：

- 被執行的檔案在禁讀資料夾裡：不能執行。
- 連結在禁讀資料夾裡、目標在外面：一樣不能執行。所以 shims 與副本要一起搬。
- shims 與副本在外面、整個 daemon 目錄禁讀：`rush` 照常執行指令。所以 socket 與資料不用搬。

選 `~/.<通道>/rush`，因為它在 `~/Library` 與 `/tmp` 之外、路徑短，Rusterm 本來就用 `~/.<通道>` 放 profile，長 socket 路徑時也用同一個資料夾。`~/.local/share/<通道>` 較深，也要多一個不屬於 Rusterm 的上層資料夾。

macOS 的 Unix socket 路徑上限是 104 bytes（含結尾的 NUL）。`<daemon 目錄>/rpc.sock` 超過上限時（家目錄路徑很長），daemon 目錄改用 `~/.rusterm/rush`。`rush --daemon` 只有一個 `--dir`，所以 socket 不能單獨搬走。

路徑含空格。Claude Code 會替 `CLAUDE_CODE_SHELL_PREFIX` 加引號（Bash tool 與 hooks 都實測過）；自己寫的腳本引用 `$RUSH_SHIM_DIR`、`$RUSH_DAEMON_DIR` 時要加雙引號。

### 各 agent 的 sandbox

| Agent | 依據 | 讀取範圍 |
|---|---|---|
| `agy` | 它的 changelog 與 [官方 sandbox 文件](https://antigravity.google/docs/sandbox/) | 預設禁讀 `~/Library/Application Support`；使用者可以用規則放行。 |
| Claude Code | [官方文件](https://code.claude.com/docs/en/sandboxing) | 預設可讀家目錄，可以用 deny 規則禁讀指定路徑。Application Support 與 `~/.rusterm` 沒有提到。 |
| Codex | [官方文件](https://learn.chatgpt.com/docs/permissions) | 可以把指定路徑設為 `deny`。預設能讀什麼沒有說明。 |

Claude Code 與 Codex 的行為都沒有實測。

#### `#476` 搬遷後的最新可驗證事實（`Rusterm 0.9.4` + `agy` `1.6.4` 互動分頁）

這段紀錄的是 **2026-12-29 Taiwan，既有觀察，未於此輪重跑** 的互動分頁現象；本輪未驗過 IDE 或 print mode，也與資料夾／工作區信任（[#493](https://github.com/chrischeng-c4/rusterm/issues/493)）分離：

- `#476` 先前的測試只證明：在**合成** `sandbox-exec` 規則禁止讀取 `~/Library/Application Support` 時，新路徑（`~/.<channel>/rush`）的**替身測試**可執行；並未證明實際 `agy` 已在新路徑成功。
- 重新開啟舊分頁只會帶入新路徑，**不能保證**修好這次命令外殼被拒絕的情況。
- 在三個 `Rusterm 0.9.4` + `agy` `1.6.4` 互動分頁（`2026-12-29 Taiwan`，既有觀察，未於此輪重跑，對 `1.6.4` 仍有效）中，**原生讀寫工具仍可使用**，但命令外殼在啟動 Rush 的 `zsh` shim 前即遭 `sandbox-exec` 拒絕（exit `71`，`Operation not permitted`），即使目標檔案存在、可執行且與包內同檔。
- **`agy` `1.6.5` 單次 print 模式紀錄（不可當正式修復驗收）**：僅在一個私有空目錄、保留原防護的情況下執行一次 print 模式，要求一個無副作用的固定輸出。觀察到 shell 請求事件，輸出含拒絕提示，且**未觀察到成功的工具結果**。當時紀錄未區分工具輸出或模型文字，因此**不能宣稱**是哪個路徑或哪一條沙箱規則拒絕。
- 新舊 Rush 可能依 [bundled-rush.md](bundled-rush.md) 共用同一個 shim 入口而混版，但目前**並無證據**顯示這是拒絕的原因。
- 拒絕的具體原因細項目前**未確認**。**啟動成功或原生讀寫可用，不得當作命令外殼可用。**
- 資料夾信任（[#493](https://github.com/chrischeng-c4/rusterm/issues/493)）與系統執行拒絕（[#456](https://github.com/chrischeng-c4/rusterm/issues/456)）是兩件不同的事，前者**不會**解決後者。

#### 遇到時的建議步驟

1. **保留 sandbox 與現有草稿**；不要自動重試、更改權限或選擇繞過路徑。
2. **先辨識卡在哪個階段**：資料夾信任（`#493`）、登入狀態、原生讀寫工具，還是系統執行／命令外殼（`#456`）。
3. **保留原生檔案工作**；需要命令執行驗證的部分，交由已獲准的其他驗證者在獨立環境接手。不要替他人代答提示，也不要把未執行的測試報成通過。

使用者若另外設定禁讀整個家目錄的規則，這裡的 shims 也一樣不能執行。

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
