# Rusterm

用來管理多個 AI agent 的終端機。以 Rust 開發：框架是 [Weave](https://github.com/chrischeng-c4/weave)
（`weave-desktop`，仍是實驗性質），元件庫是 [Surface](https://github.com/chrischeng-c4/surface)。

延伸閱讀：
- [Hive 本機工作流](docs/hive.md)（試用功能，預設關閉。Agent Profiles、平行派工、交叉審查和本機驗收）
- [Control Plane, CLI & MCP Server](docs/control-plane.md)（`rusterm` CLI、`/tmp/rusterm-ctl-<uid>.sock` JSON-RPC、`rusterm mcp`）
- [Terminal Input, Selection & Font Rendering](docs/terminal-input-and-rendering.md)（滑鼠與選取、`Shift+Enter`／IME／`!` 智慧貼上、系統 fallback 字型與彩色 emoji）
- [The window never waits for rustermd](docs/window-and-rustermd.md)（視窗的主執行緒不等 `rustermd`：背景讀畫面、每個分頁依序送出輸入、控制指令移出主執行緒；#174 的設計）
- [A hidden window stays awake while there is work](docs/app-nap.md)（有 agent 工作或控制指令時，macOS 不壓低看不見的視窗；閒置時照常省電）
- [System & Per-Session Agent Tree Metrics](docs/system-metrics.md)（零子行程 macOS 核心資源取樣與遙測面板）
- [Tab Inspector](docs/inspector.md)（分頁右側 Inspector 的技術文件與設計：狀態、資料來源、後台資料契約、`Start Claude` 命名規則、還原與測試對照）
- [Ember bridge](docs/ember-bridge.md)（本機 agent session 透過 Ember 接任務的設計；2026-12-20 核准，排在 0.7.0 之後實作）

## 查看版本

按 `⌘,` 開啟 **App settings**，在 **Build versions** 查看 Rusterm、Rush、Weave 和 Surface 的版本。終端可執行 `rusterm --version`、`rusterm -V` 或 `rusterm version`。

每次開啟設定或查詢 CLI 版本時，Rusterm 依新分頁的 shell 優先順序（`RUSTERM_SHELL`、`~/.local/bin/rush`、`PATH`）查詢 `rush --version --json`，舊版則讀取 `rush --version`。更新 Rush 後重開設定即可查看新版本。已經在執行的 shell 仍使用原版本。設定頁在背景查詢，找不到 Rush、指定其他 shell 或查詢失敗時顯示 `unavailable`。範例模式不啟動 Rush。

Rusterm、Weave 和 Surface 的版本在建置時寫入執行檔，依賴版本取自 `Cargo.lock`。更新 App 後，CLI 會顯示磁碟上的版本，已開啟的視窗則保留原版本直到重啟。`rusterm --version --json` 提供 `rush`、`weave`、`surface` 各自的 `version` 和 `git_sha`。`expected_rush_sha` 與 `expected_rush_tag` 是打包時配對的 Rush commit 與標籤（見根目錄的 `rush.pair`）。舊版 Rush 缺少 SHA 時顯示 `null`。設定頁另列出執行中的 daemon 版本和同步狀態。參閱[版本同步、首次遷移及回復流程](docs/rush-upgrade.md)。

## 模型

- **Profile** 在 Workspace 上一層。每個 Profile 各自保留 Workspace 清單、排序與篩選、選取位置、分頁和 Claude Code 登入設定。
- **Workspace**：使用者自己命名的一組 session。rusterm 不假設它是 project 或 repo。
- **Session**：一個分頁，等於一個工作資料夾加上在裡面執行的程式（`claude`、`codex`、`agy` 或 shell）。
  分頁標題是資料夾名稱；資料夾是 git checkout 時會顯示 branch。

## 個人和公司 Claude Code 帳號

1. 保留內建的 **Default**。它沿用原本的 `~/.claude/` 和 Claude Code 原生登入。名稱固定，無法刪除。
2. 在側欄頂端按 **Default → Add profile…**，輸入例如 `Work`，再按 **Create profile**。若有兩個短名稱，可直接點分段按鈕切換，更多選項在旁邊的 `⋮`。
3. 在 **Profile settings** 按 **Sign in**，在獨立終端完成 `claude auth login` 的企業 OAuth 流程。也可以在 **API key → Add or replace…** 手動輸入 Anthropic API key。Rusterm 會向官方 Models API 驗證，成功後才寫入 macOS 鑰匙圈。
4. 兩種方式可以並存，共用這個 Profile 的 Claude 設定與歷史。第一次成功設定會成為新分頁的預設方式。用 **New tabs** 切換預設值。只想為這次選擇時，按 **New tab with…**，或右鍵點分頁列的 `+`。分頁上方會顯示 Profile 和登入方式。切換預設值不會更改已開啟或復原的分頁。
5. 按 **Copy workspaces…** 批次複製其他 Profile 的工作區設定，或用 **New workspace** 從頭建立。複製後仍指向原本的本機資料夾，兩邊都能看到檔案修改。執行中的程序、分頁和 Claude 對話不會複製。

自訂 Profile 的設定目錄是 `~/.rusterm/profiles/<id>/claude/`。重新命名不會改變 ID。要移除 Profile，請先結束工作區、暫存的分頁與進行中的 Pipeline。移除會保留 Claude 檔案、登入與鑰匙圈項目。若希望一併登出或移除本機金鑰，請先按 **Sign out** 或 **Remove key**。移除本機金鑰不會在 Anthropic 撤銷它。

Rusterm 透過 Profile 專用的 `claude` 啟動器檢查登入來源，來源不符會停止啟動。若 Shell 自訂 alias 或 PATH，請用 `"$RUSTERM_CLAUDE"` 明確呼叫啟動器。直接執行另一份 Claude 二進位檔會繞過這項檢查。Profile 共用同一個 macOS 使用者權限。詳見[操作與介面規格](design/profiles.md)。

## 結構

- `src/profiles.rs`、`src/profile_view.rs`、`src/auth.rs` 處理 Profile 狀態、切換介面與 Claude Code 憑證。
- `src/lib.rs`：模型與狀態操作（不依賴 signal，可單獨測試）、`app()`（範例資料）、`live_app()`（真的 shell）、快捷鍵。
- `src/strip.rs`：分頁列目前捲到哪裡、文字用 app 的字型量起來多寬。
- `src/view.rs`：畫主視窗（圖示是 Surface 的 Material Symbols）。view function 只讀狀態，控制項帶著修改 signal 的 `Action`。
- `src/live.rs`：活的終端機畫面，連接 `terminal::Terminal` 與 Surface：重畫、尺寸、鍵盤、IME、選取、剪貼簿、捲動。
- `src/claude_session.rs`：零子行程走訪分頁 shell 程序樹（`libproc`），讀取各 Profile 的 `<claude-dir>/sessions/<pid>.json` 偵測並驗證進行中的 Claude Code `sessionId`。
- `src/claude_scan.rs`：由 `rustermd` 執行的分頁，其 Claude Code `sessionId` 偵測：背景執行緒上一次走訪程序表即服務所有此類分頁（不在 UI 執行緒），只有結果改變時才通知視窗。
- `src/sort.rs`：共用排序模式（`Manual` / `Status` / `Name` / `Recent`）、狀態緊急度排名與零依賴自然數排序 `natural_cmp`。
- `src/store.rs`：重新啟動後要保留的內容，寫進檔案與讀回。
- `src/sessions.rs`：每個分頁背後的終端機：開啟、軟關閉（60 秒活體寬限期與背景到期收割）、立即復原、強制關閉、哪一個在畫面上。
- `src/layouts.rs`：把分頁版面交給 `rustermd` 留給下一個視窗，以及視窗結束時最後一秒的計時。
- `src/dialog.rs`：「New workspace」、「Workspace settings」、關閉確認與 `⌘⌥T` Quick Tab Picker 對話框。
- `src/new_workspace.rs`：對話框狀態與非同步資料夾列舉／驗證（在獨立 thread 執行）。
- `src/discover.rs`：零子行程 workspace 結構探索（`repo` / `group` / `folder`）與 sibling git worktree（Grouped 或 Alongside）建立。
- `src/control.rs`：`0600` 本地 Unix domain socket 控制面（`/tmp/rusterm-ctl-<uid>.sock`）。
- `src/cli.rs`、`src/mcp.rs`：`rusterm` CLI（`profile`、`ws`、`tab`、`pipeline`）與 MCP stdio server（`rusterm mcp`，27 個工具，啟用 Hive 時另有 7 個）。
- `src/open_files.rs`：`rustermd` 啟動時提高自己的開檔上限，讓分頁數不受 macOS 預設的 256 限制；分頁的程式仍使用原本的上限（詳見 `docs/open-files.md`）。
- `src/hive/`、`src/hive_view.rs`：由 `rustermd` 持有的 SQLite 工作流、Claude Code／Codex／agy 背景任務，以及側欄 Pipelines 和 Settings → Agent profiles。需以 `RUSTERM_HIVE=1` 啟動，預設關閉。
- `src/links.rs`：`⌘+Click` 偵測（`http(s)://` URL、`path:line:col`、`! <cmd>` 區塊）、可視 `! <cmd>` 浮動按鈕掃描與非阻塞 `/usr/bin/open`。可能執行程式的檔案只用 `open -R` 在 Finder 顯示（`src/opening.rs`）。
- `src/notify.rs`：背景 macOS Notification Center 通知與 Dock 提醒（純 Obj-C runtime FFI）。
- `src/awake.rs`：有程式工作或控制指令進行時，請 macOS 不要對看不見的視窗啟用 App Nap（詳見 `docs/app-nap.md`）。
- `src/wake.rs`：以單一共用背景計時器（`SharedWaker`）限制終端機喚醒視窗的頻率，避免每個分頁各自開啟睡眠執行緒。
- `src/git_head.rs`：不啟動子行程、直接讀取 `.git/HEAD`（含 worktree `gitdir:`）並以 `(dev, ino, mtime)` 快取偵測 git branch。
- `src/rush_bridge.rs`：自動監管 `rush --daemon`、建立 `shims/` 並注入多 agent 環境變數，以及透過 `rpc.sock`（與 Seatbelt POSIX FIFO 後備）輪詢遙測與控制並行閘門（gate）。
- `src/sys_metrics.rs`：不啟動子行程、直接呼叫 macOS Mach／IOKit（快取 `IOAccelerator` 與 `IOBlockStorageDriver` handle）／`statvfs`／`libproc` 每 2 秒取樣主機資源與各分頁程序樹（詳見 `docs/system-metrics.md`）。
- `src/telemetry_view.rs`：頂部列 `sys-capsule` 與 `rush` 膠囊，以及採用固定槽位虛擬化（fixed-slot virtualization）的主機資源、分頁程序樹與 Rush 遙測面板。
- `src/cells.rs`：把畫面快照轉成 Surface 的 `CellGrid`（顏色、樣式、選取範圍）。
- `src/input.rs`：把按鍵與貼上的文字編碼成送進 PTY 的位元組。
- `src/look.rs`：所有顏色與字型。要改配色或字型，改這個檔案。
- `src/main.rs`：建立視窗，把 host 的 wake handle 交給 app。

`Cargo.toml` 裡 Surface 的網址與 `rev` 必須和 Weave 用的完全相同，否則 Cargo 會建出兩份 Surface。

## 終端機層

`src/terminal/` 在 PTY 裡執行程式，把輸出解析成字元格快照。不依賴 UI 框架。

- VT 解析使用 `alacritty_terminal`。它會丟掉不認得的 OSC，所以 OSC 7501 由 `src/terminal/status.rs`
  讀同一份位元組（見下面的「Agent 狀態」）。
- shell 依序取用：
  1. `RUSTERM_SHELL`（路徑或 `PATH` 上的名稱）。指到不是可執行檔的東西就是錯誤，不會改用別的。
  2. App 內附的 rush（`Contents/Helpers/rush`；實際執行的是它在 `~/.rusterm/rush/bin` 的穩定副本，見 [docs/bundled-rush.md](docs/bundled-rush.md)）。
  3. `~/.local/bin/rush`（rush 的安裝位置）。
  4. `PATH` 上的 `rush`（不含分頁的 shim 資料夾）。
  5. `$SHELL`，分頁裡會提示找不到 rush。
  全部都沒有時，分頁顯示錯誤。
- 啟動 `rush` 時會以 login shell（`-l`）啟動，確保直接取得完整開發環境 `PATH` 與 locale。
- 子行程的環境：`TERM=xterm-256color`、`COLORTERM=truecolor`、`TERM_PROGRAM=rusterm`；
  `TERM_PROGRAM_VERSION` 是 Rusterm 版本（`rusterm --version` 開頭的版本號，例如 `0.9.5`），
  `LC_TERMINAL=rusterm` 與 `LC_TERMINAL_VERSION`（同一版本號）可透過 ssh 的 `SendEnv LC_*` 帶到遠端。
  每個分頁有 `RUSTERM_TAB_ID`：建立分頁時產生的 UUID，隨 workspace 一起保存；重新啟動、
  重新連上 `rustermd`、移動、釘選、排序與 `tab reopen` 都不會改變它。舊版保存的分頁在第一次載入時取得 id。
  `RUSTERM_SESSION_ID` 仍是小整數，**重新啟動後可能改變**；要保存分頁參照請用 `RUSTERM_TAB_ID`。
  另外有 `RUSTERM_WORKSPACE`，control server 啟用時也會自動注入 `RUSTERM_SOCKET`。
  `rusterm tab ...` 指令與 MCP 工具的分頁 `<id>` 兩者都接受。
  沒有任何 locale 變數時設 `LC_CTYPE=UTF-8`。
- 程式查詢前景色與背景色（OSC 10、OSC 11）時，回覆畫面實際使用的顏色。

## 目前狀態

已有主視窗版面：workspace 側欄（篩選、狀態計數）、session 分頁、資訊列、快捷鍵列。

啟動後有一個家目錄的 workspace 和一個 shell 分頁。`⌘T` 或分頁列的 `+` 開新分頁，
分頁上的 `×` 或 `⌘W` 軟關閉分頁（寬限期 60 秒內保留活體 PTY，零重繪開銷；關掉最後一個分頁時會開一個新的 shell），
按 `⌘⇧T`（或從分頁清單 `#tab-list` 底部點選「Reopen closed tab」）可在 60 秒內無損秒回原活體行程與完整 scrollback，
超過 60 秒背景自動釋放 PTY 後仍保留最多 20 筆紀錄並在原目錄冷重開分頁、自動執行 `claude --resume <id>` 接回原 Claude 對話。
結束或重新啟動 Rusterm（`⌘Q`、`rusterm restart`）時會一併終止並回收所有寬限期內的行程，不殘留孤兒程序；已關閉的分頁不會再出現，也不能再復原。
背景分頁的程式繼續執行，但輸出不重畫畫面；只有回報的狀態改變時才重畫。

分頁標題是它的 shell 目前所在資料夾的名稱（家目錄是 `~`），資訊列顯示完整路徑。路徑是向系統問 shell 行程
得到的（`proc_pidinfo`），shell 不需要任何設定。只在有輸出時讀取，最多每 0.1 秒一次，名稱改變才重畫。
分頁上的名稱超過 28 欄（中文字算 2 欄）時截斷並加上「…」。
限制：`cd` 之後完全沒有輸出的話，要到下一次輸出才更新；在分頁裡另外啟動的子 shell，它的 `cd` 不會反映。
shell 結束時分頁會顯示結束代碼或 signal，按「Start again」在原分頁開新的 shell；
啟動失敗時，分頁裡顯示錯誤訊息。

`cargo run -- --sample` 改顯示範例資料（`src/sample.rs`），不啟動任何程式，用來和設計稿比較。

終端機畫面：

- 16 色、256 色、truecolor、粗體、淡色、底線、刪除線、反白、中日韓寬字元、游標。
  斜體目前不會畫出來（Surface 的 `CellGrid` 還不支援）。
- 終端機與符號字型：內嵌 JetBrains Mono 13 px（透過將記憶體中的 `calt` 改名為 `calu` 關閉連字）與 Roboto Flex 400／500；並透過 `HostConfig::with_font_file` 以零拷貝 `mmap` 載入 macOS 系統字型（`Menlo.ttc`、`Apple Symbols.ttf`、`STIXTwoMath.otf`、`ZapfDingbats.ttf`、`Apple Braille.ttf`、`Apple Color Emoji.ttc`）與使用者 Nerd／Powerline／Symbols 字型，同時保留 `alacritty_terminal` 的 `zerowidth()`（`VS16`、ZWJ、國旗 Regional Indicator）以正確繪製彩色 emoji 與 TUI 符號。詳細見 [docs/terminal-input-and-rendering.md](docs/terminal-input-and-rendering.md)。
- 16 個 ANSI 色是終端機自己的色盤（`src/look.rs`），和介面的 Material 色彩分開。一般的紅到青六色當文字時，
  與終端機背景的對比至少 4.5:1；當背景時，與預設文字的對比至少 3.2:1。
- 視窗大小改變時，PTY 的欄列數跟著改變；`⌘+`／`⌘-`／`⌘0` 與觸控板捏合手勢可動態縮放終端機字體（9–28 px）。
- 捲動與邊緣自動捲動：滑鼠滾輪支援 scrollback、TUI mouse reporting、alternate screen（`?1007h`），按住 `Option` 可強制捲動本地 scrollback；拖曳選取超出上下邊緣時會依距離自動捲動。
- 終端支援 `Shift+Enter`（`\x1b[13;2u`）、Kitty CSI-u、`Option+←/→`、`Option+Backspace`/`Enter`，並會自動復原 `terminal-screen` 的鍵盤焦點。
- 使用注音輸入法時，終端依 macOS 鍵盤配置處理 `⌘C`／`⌘V`。組字期間由輸入法接管按鍵。
- 可視 `! <cmd>` 區塊右側提供浮動 Run（`▷`）、互動終端（`>_`）與 Copy（`❐`）按鈕（亦支援貼上或 `⌘+Click` 自動展開換行並在 Claude Code 內送出 `!` 進入 bash mode，細節見 [docs/terminal-input-and-rendering.md](docs/terminal-input-and-rendering.md)）。

## 重新啟動之後

workspace（名稱、資料夾、順序、釘選狀態、分頁排序模式與Profile 內的 workspace 排序模式與篩選文字）、它們的分頁（順序、目前所在資料夾、釘選狀態、最後狀態 `last_status` 與任務摘要 `task_summary`，以及進行中的 Claude Code `claude_session_id`），以及選取的 workspace 與分頁，關掉 rusterm 再開仍在。輸出、捲動紀錄與視窗大小不保存。

- **一般分頁**：在原本的資料夾開一個新的 shell，到第一次顯示時才啟動；在那之前分頁會先顯示上次儲存的資料夾名稱與狀態（待重啟後的即時回報更新）。資料夾不見了的分頁會顯示「shell 沒有啟動」的畫面，可以重試。
- **Claude Code 分頁背景自動恢復**：rusterm 會在不啟動子行程的前提下，透過 `libproc` 偵測每個分頁程序樹對應的 `<claude-dir>/sessions/<pid>.json` 並記錄 `claude_session_id`（離開 Claude 回到 shell 時會自動清除）。重新啟動時，只有正在顯示的分頁和釘選的分頁會啟動 shell 並送出 `claude --resume <id>`；釘選分頁每次啟動 4 個。知道對話上次的 effort 時，送出的指令帶 `--effort <level>`。仍在 `rustermd` 執行的分頁照常接回。其他 Claude 分頁顯示月亮圖示（Not started），保留名稱、資料夾、釘選和對話 id，第一次顯示時才啟動並續接（見 [docs/restart-window.md](docs/restart-window.md)）。啟動後先還原上次的 `claude` 標記與狀態／任務摘要，直到恢復後的 session 送出即時 OSC 7501 回報。
  - 存的是分頁終端正在顯示的對話。對話移到背景（`←`）時，依前景 transcript 結尾的 `continued-in` 紀錄存背景 session 的 id（之後又在前景對話就存前景的；紀錄與 `parkedJobId` 不一致或讀不出時不改）；`claude attach` 或 `claude --resume` 接上執行中的背景 session 時，從啟動參數辨認。只掛在分頁程序樹底下的背景 job、`claude -p` 與 SDK 的執行不算該分頁的對話。無法判斷時保留原本的 id。舊版 Hangar 的 `hangard` 沒有分頁 id 或版面資訊時，不以資料夾猜分頁。同一個 id 寫入 `workspaces.json` 時只留在顯示它的分頁。
  - 這些欄位是 Claude Code 未公開的格式（以 2.1.353 查證）。欄位不見時，存分頁自己的 session id。

檔案是 `~/Library/Application Support/rusterm/workspaces.json`，只有使用者能讀，內含版本號。
變更後不到一秒就在背景寫入：先寫同一資料夾的暫存檔、同步到磁碟，再改名覆蓋。`--sample` 與 `--smoke`
不讀也不寫它。

- 改名前的版本（Hangar）資料格式升級：第一次讀取 v1 會把原本的 Workspace 放入 Default，保留同目錄下的 `workspaces.json.v1.bak` 並寫入 v2。含 Profile 的版本使用協定 2 的背景程序。升級前先在舊版存好工作並停止舊版 daemon。若要降版，先結束新版及其 daemon，另存 v2，再從 v1 備份還原。舊版無法讀取後來新增的 Profile。完整步驟見[升級到含 Profile 的版本](docs/upgrading-to-profiles.md)。
- 重新開啟視窗時，若 `rustermd` 仍有執行中的分頁，視窗會連回這些 session，不會開新的 shell。此時分頁的釘選、名稱與 Auto-Ask 覆寫、workspace 的釘選、分頁排序與 workspace 排序、字型大小與全域 Auto-Ask 設定，都從檔案讀回並在視窗建立前套用，檔案內容不會被預設值覆寫。分頁依 `tab_id` 比對；沒有 `tab_id` 的舊版 Hangar 的 `hangard` 則依 workspace 名稱、位置與資料夾比對。檔案裡找不到對應的執行中 session（例如用 CLI 開的）仍會顯示，但不釘選。
- 檔案損壞時開啟預設視窗，原檔改名為 `workspaces.json.damaged-<時間>` 保留。
- 較新版本的 rusterm 寫的檔案、或讀不了的檔案：開啟預設視窗，不覆蓋，這次的變更不保存（訊息印在 stderr）。
- 寫入失敗（磁碟滿、沒有權限）不影響視窗，下一次變更再試。
- 同時開兩個 rusterm 視窗時檔案不會損壞，但後寫入的那個蓋掉另一個的內容。

## 分頁列

分頁放不下時，分頁列可以用滑鼠滾輪或觸控板左右捲動，被切掉的一側淡出。用快捷鍵、點擊、開關分頁、
切換 workspace 或改變視窗大小之後，選取的分頁會完整捲進畫面；分頁狀態改變不會移動分頁列。
分頁列右邊的數字按鈕打開所有分頁的清單：點一列（或用 `↑` `↓` 與 `Enter`）切換，`Esc` 關閉。

分頁寬度由 Surface 直接以 app 的字型排版量測，捲動位置由 Surface 擁有，切掉的一側使用 Surface 原生 `EdgeFade` 淡出。比整個分頁列還寬的分頁（分支名稱很長時）顯示它的結尾和關閉按鈕。清單固定 240px 寬。

## Workspace 管理與通知

側欄只有工作區清單會上下捲動。Profile、搜尋、排序與底部工具列保持可見。需要更多列時，到 **Manage profiles… → Compact** 切換為單行。隱藏 Profile 的通知僅顯示 Profile 與狀態。

在 **Workspace settings** 選 **Alongside** 後，從 `spec-platform/main` 建立 `wt-probe` 會放在 `spec-platform/wt-probe`。**Grouped** 的路徑則是 `spec-platform/main-wt/wt-probe`。主 checkout 在名為 `main` 的資料夾時，新 workspace 預設用 **Alongside**，其他用 **Grouped**。從 `spec-platform/main` 建立且沒有取名的 workspace 叫 `spec-platform`。既有 workspace 的名稱與設定不變，規則見 [docs/worktree-layout.md](docs/worktree-layout.md)。既有 worktree 保持原位。快速開啟、CLI 與 MCP 共用這項設定。

```sh
rusterm ws update --worktree-layout alongside
rusterm tab open --worktree wt-probe --branch feat/probe --base main
```

側欄篩選欄旁的 `+` 開啟「New workspace」對話框；頂部列右側提供編輯（鉛筆）、上移／下移排序與關閉（`×`）按鈕。

- **建立 workspace**：
  - `Browse…` 按鈕開啟原生 macOS Finder 資料夾選擇器（預設從 `$HOME/repos` 或 `$HOME` 開啟）。
  - 開啟時若欄位為空，會立即列出 `$HOME` 下的子資料夾供快速點選（跳過 `Desktop`、`Documents`、`Downloads`、`Library`、`Movies`、`Music`、`Pictures` 等受 TCC 保護目錄的內容偵測）。
  - Folder 欄支援 `~` 展開、即時過濾（不分大小寫，最多 50 筆）、`git` 標記（含 worktree），並可用 `↑` / `↓` 選擇列、`Tab` 補完。
  - Name 預設跟隨資料夾名稱（若撞名則自動補 `-2`、`-3`…），手動編輯後固定；清空則恢復使用資料夾名稱。所有 profile 共用唯一名稱（不分大小寫與隱形字元，且不可含 `:`），見 [docs/pane-names.md](docs/pane-names.md#workspace-names)。所有列舉與驗證皆在背景 thread 執行。
- **Workspace settings（鉛筆按鈕）**：可同時修改現有 workspace 的 `Folder` 與 `Name`（不影響執行中的分頁，新分頁與 `⌘⌥T` 探索會套用新路徑；對應 RPC `workspace.update`）。名稱重複、含 `:` 或超過長度上限時，對話框保留輸入並停用 **Save**，不修改任何欄位。
- **釘選（Pin）與排序**：
  - Workspace 與分頁皆採嚴格分區不變量 `[Pinned: 0..pinned_count] | [Unpinned: pinned_count..len]`：Pinned 區永遠維持手動順序且防止誤關；Unpinned 區可選 `Manual`、`Status`（`Failed > Waiting > Running > Done > Idle`）、`Name`（自然數排序，如 `qa-5` < `qa-9` < `qa-10` < `qa-111`）或 `Recent`（依最近活動排序）。
  - 側欄頂部排序按鈕（`#workspace-sort`）切換 Workspace 排序，右鍵點選 Workspace 列可 Pin／Unpin、開啟設定、區內上移／下移或關閉；頂部列上下箭頭或 `⌘⇧↑` / `⌘⇧↓` 可在所屬分區內調整 Workspace 順序（移動 Unpinned 項目時自動切回 `Manual`）。
  - 分頁右鍵選單提供 Pin／Unpin、區內左移／右移與關閉；`⌘⇧←` / `⌘⇧→` 可在所屬分區內左右移動目前分頁；分頁清單下拉選單（`#tab-list`）頂部可為每個 Workspace 獨立切換 Tab 排序模式。
- **關閉 workspace（`×` 按鈕）**：若該 workspace 沒有 `Running` 或 `Waiting` 的 session 會直接關閉；若有作用中 session，會跳出「Close workspace」確認對話框以免誤關。
- **背景 macOS 通知**：當 `Rusterm.app` 位於背景（非作用中視窗），任何 session 轉為 `Waiting`（例如等待使用者回覆）或以非 0 結束代碼／signal 結束時，會發送 macOS Notification Center 通知與 Dock 提醒（每個 session 有 15 秒冷卻時間；`--sample` / `--smoke` 不啟用）。

## Agent 狀態

分頁的狀態來自程式自己的回報：[Program Status Protocol](https://www.superlogical.com/rex/docs/build/program-status)
（OSC 7501，revision 0.4）。Claude Code v2.1.295 以後，終端機回覆它的查詢時就會回報。

| 回報 | 分頁狀態 |
|---|---|
| `blocked` | Waiting |
| `error` | Waiting（還沒有自己的設計，先讓 `⌘J` 找得到） |
| `done` | Done |
| `working` | Running |
| `idle`，或沒有回報 | Idle |

- 一個終端機有多筆紀錄時，最急的那一筆決定分頁：`blocked`、`error`、`done`、`working`、`idle`。
- 那一筆（或它的上層紀錄）的 `app` 是 `claude-code` 時分頁標示 `claude`，是 `codex`／`codex-cli`／`openai-codex` 時標示 `codex`，是 `agy`／`agy-cli`／`antigravity`／`antigravity-cli` 時標示 `agy`，其他情況標示 `shell`。
- `done` 和 `error` 在使用者對該終端機按鍵、輸入或貼上後變成 Idle；只切到那個分頁不會。
- `working`、`blocked`、`idle` 在 shell 提示符號（OSC 133 A）、程式結束時移除。zsh 預設不送 OSC 133，
  所以送出回報的 job 消失、或 shell 回到前景時也會移除。
- 只是被停止的 job（`Ctrl+Z`）例外：回報先收起來，分頁照一般 shell 顯示；同一個 job 回到前景（`fg`）時放回，
  不必再回報一次。停止期間被結束（含 `kill -9`）的程式、在背景繼續過的程式，以及可能已經過期的回報，不放回（見 [docs/message-and-draft.md](docs/message-and-draft.md#a-program-that-was-stopped)）。
- 回報是不可信的輸入：超過規格限制、base64 解不開或含控制字元的回報整筆丟棄；寫回 PTY 的只有查詢回覆。
  `title`、`msg`、`progress` 驗證後會顯示在 Inspector。

## Agent 的提問

Agent 需要您做選擇時，可用 MCP 工具 `rusterm_ask_user` 或指令 `rusterm ask`，在該分頁的終端機下方顯示 1 到 4 個選擇題。分頁會標示為等待中，⌘J 可跳到問題；回答只送回發問的程式，不會打進終端機。Claude Code 自己的提問工具（`AskUserQuestion`）也會顯示在同一處。這只用來做選擇，不是授權。詳見[提問規格](docs/ask-user.md)。

## 從 Claude Code 執行互動指令

需要互動終端的登入、驗證或選單指令，可在 Claude Code 的 `!` 模式執行 `rusterm tty -- sc auth`，或點 `! sc auth` 建議旁的終端機圖示（`>_`）。等新分頁出現輸入提示再鍵入憑證。請勿把憑證放在命令列。

Rusterm 在原工作目錄開一個暫時分頁。原命令等待，結束時只收到簡短狀態與結束碼，沒有鍵盤輸入、stdout 或 stderr。關閉暫時分頁代表取消。結束時若仍停在該分頁，焦點會回到來源分頁。Rusterm 不會額外代打訊息。實測 Claude Code 2.1.351 的 `!` 模式會自行把指令與結果送進下一輪請求，其他版本的行為可能不同。詳見[互動終端](docs/control-plane.md#interactive-terminal)。

## 讓 agent 認識 Rusterm

Rusterm 在分頁裡的 agent 啟動時提供[啟動提示](docs/agent-context.md)，讓 agent 知道如何查詢自己的身分、探索 workspace、開分頁與協調其他 agent。提示只含固定文字與變數名稱，不掃描專案或讀取分頁內容，也不修改 `~/.claude`、`~/.gemini`、`CLAUDE.md` 或 `AGENTS.md`。詳見[啟動 hook](docs/start-hook.md)。

- **Claude Code** 由 Rusterm plugin 裡的 `SessionStart` hook 取得提示，任何 shell 都一樣；啟動、接續、`/clear` 和壓縮對話後都會有一份。`rusterm wt new` 啟動的 `claude` 仍以 `--append-system-prompt` 附加。比舊版的 system prompt 位置弱一些。
- **agy 與 codex** 由 hook 取得提示。在 Rusterm 0.9.4 與配對 Rush 0.9.4 的新整合分頁裡，直接輸入 `agy` 或 `codex` 就會自動帶入 `--no-server` 或 `--no-daemon` 與啟動 hook（[rush#366](https://github.com/chrischeng-c4/rush/issues/366)）。舊版 Rush 不會依變數補參數，既有分頁沿用原本環境。更新後請依 `rusterm update` 的提示重啟，詳見[更新說明](docs/update.md)，並在新版視窗另開 Rush 分頁。細節見[統一啟動規格](docs/agent-launch.md)。
- **MCP** 已連上 `rusterm mcp` 的客戶端會在初始化收到 `instructions`。是否將它帶給模型由客戶端決定。未自動註冊或變更任何 agent 的設定。
- **手動查閱** 任何 agent 或使用者都能執行 `rusterm help agent`，查看啟動提示和[操作範例](docs/agent-guide.md)。查說明不需要啟動視窗、連線或取得其他分頁的資料。

單次略過可用 `RUSTERM_AGENT_CONTEXT=0 claude`，整個 shell 可執行 `export RUSTERM_AGENT_CONTEXT=0`。詳見[控制介面](docs/control-plane.md)。

## 一個指令開始新工作

`rusterm wt new <name> --prompt "…"` 會從最新的 `origin/main` 開新的 worktree 與分支，在裡面開分頁並啟動 Claude Code。加上 `--agent claude|agy|codex` 可切換 agent。資料夾或分支已經存在時會停下，不沿用舊的。`--model` 交給所選 agent，`--effort` 支援 `claude`、`agy`（`low`、`medium`、`high`、`xhigh`、`max`）與 `codex`（轉成 `-c model_reasoning_effort=<level>`）；可用 `rusterm agent models` 查看各 agent 的模型與強度清單。已有資料夾不建 worktree 時，執行 `rusterm tab open --cwd <dir> --agent <agent>`，MCP 工具為 `rusterm_open_tab`。每個分頁都能用 `--session-name` 取名，之後用 `rusterm tab rename` 修改，詳見[名稱](docs/pane-names.md)。MCP 工具 `rusterm_new_worktree` 與 `wt new` 相同。詳見[新工作](docs/new-work.md)、[統一啟動規格](docs/agent-launch.md)與[模型與強度清單](docs/agent-catalog.md)。

App 設定的 **Rusterm Skills and Startup Text**（預設 On）讓 Rusterm 分頁裡的 Claude Code 有 `/rusterm:new-wt` skill（需 Claude Code 2.1.280 以上）和關於 Rusterm 分頁的啟動文字，不用手動安裝。Off 就是一般終端機。變更只影響之後開的分頁。

## Rush 加速與遙測面板

當分頁使用 `rush` 作為 shell 時，rusterm 會自動在 `~/Library/Application Support/rusterm/rush`（權限 `0700`）啟動 `rush --daemon`、在 `~/.rusterm/rush` 建立 `shims/`（`rush-agent`、`rush`、`sh`、`bash`、`zsh`），並為每個分頁注入 `RUSTERM_SESSION_ID`、`RUSH_DAEMON_DIR`、`CLAUDE_CODE_SHELL_PREFIX`、`RUSH_LOGIN_SHELL`、`SHELL`、`RUSH_SHIM_DIR` 與前置 `PATH`。

- 這些檔案不放在 `/tmp`：啟動分頁前和之後每 2 秒檢查一次，缺少或指向舊執行檔的 shim 會重建，沒回應的 daemon 會重啟。
- shims 建不起來時，分頁照常啟動但不注入 `CLAUDE_CODE_SHELL_PREFIX` 與 shim `PATH`，原因寫到 stderr。
- 舊版 Hangar 在這個變更之前啟動的分頁仍使用舊的 `/tmp/hangar-rush-<uid>`，重新啟動分頁後才換到新位置。
- 路徑長度上限、退回行為等細節見 [docs/rush-runtime.md](docs/rush-runtime.md)。

- 頂部列右側的 `sys-capsule`（`CPU · Mem`，GPU ≥ 20% 或可用磁碟 < 60 GB 時動態追加）與 `rush` 膠囊均可點擊或按 `⌘⇧M` 切換遙測面板（按 `Esc` 回到終端機）；主機資源採 2 秒週期與 deadband 節流，不觸發非必要重繪或磁碟寫入。
- 資訊列只顯示資料夾路徑、git branch 與 Inspector 按鈕。程式種類、session 名稱、狀態與經過時間、任務與進度、子任務、變更行數、程序樹資源（程序數／CPU%／記憶體）與 Auto-Ask 在右側的 Inspector（`⌘I`，見 [Tab Inspector](docs/inspector.md)）。終端機會少於 60 欄時（預設字型下視窗寬度小於 1116 px），Inspector 自動隱藏。Agent 分頁的 Inspector 另有 Processes 頁：列出分頁中與已離開分頁的程序（指令、執行時間、CPU、記憶體、listening port），指令文字與 port 只在此頁開啟時讀取，秘密值會遮蔽。
- 遙測面板的 Host Hardware（CPU／Apple GPU／Memory／Disk）、Session Swarm Resources（固定 6 列）、Top Command Forms（固定 10 列）與 Fallback Reasons（固定 5 列）皆採用固定節點槽位虛擬化，捲動或即時更新時不改變 MicroDOM 拓撲。

限制：判斷「哪個 job 送的」用的是讀到回報當下的前景 process group。送完回報立刻結束的程式可能被算成
shell 送的，它的紀錄要等下一個 OSC 133 A 或程式結束才移除。

## 快捷鍵與滑鼠操作

### 鍵盤快捷鍵

| 按鍵 | 動作 |
|---|---|
| `⌘T` | 在目前 workspace 開新分頁 |
| `⌘⇧T` | 復原最近關閉的分頁（跨 workspace LIFO：60 秒內無損秒回原活體 PTY；超過 60 秒冷重開並自動 `claude --resume`） |
| `⌘⌥T` | 開啟 Quick Tab Picker（自動探索 repo worktree／group 子 repo／資料夾，並可建立 sibling worktree） |
| `⌘W` | 軟關閉目前分頁（關掉最後一個時自動開新 shell；可按 `⌘⇧T` 復原） |
| `⌘←` `⌘→`、`⌘⇧[` `⌘⇧]` | 目前 workspace 的上一個、下一個分頁（頭尾相接） |
| `⌘⇧←` `⌘⇧→` | 將目前分頁在所屬分區（Pinned 或 Unpinned）內左移／右移 |
| `⌘P` | 開啟／關閉跨 workspace 分頁搜尋面板（Go to tab；以 `↑` `↓` 選取、`Enter` 切換、`Esc` 或 `⌘P` 關閉） |
| `⌘1`–`⌘9` | 側欄順序的第 1 到第 9 個 workspace；篩選中也按全部 workspace 計算，沒有那個編號就不動作 |
| `⌘↑` `⌘↓` | 上一個、下一個 workspace |
| `⌃⌘1`–`⌃⌘9` | 切換選單順序的第 1 到第 9 個 Profile（Default 是 1）；沒有那個編號就不動作 |
| `⌃⌘↑` `⌃⌘↓` | 上一個、下一個 Profile（頭尾相接） |
| `⌘⇧↑` `⌘⇧↓` | 將目前 workspace 在側欄上移／下移排序 |
| `⌘J` | 在目前 Profile 跳到下一個等待中（`Waiting`）的 session |
| `⌘⇧J` | 依序跨 Profile 尋找下一個等待中的 session |
| `⌘I` | 開啟／關閉分頁右側的 Inspector |
| `⌘⇧M` | 開啟／關閉系統資源與 Rush 遙測面板（開啟時按 `Esc` 關閉） |
| `⌘F`、`⌘G`、`⌘⇧G` | 開啟終端機搜尋列、跳到下一個／上一個符合項目（搜尋列內可用 `Enter` / `Shift+Enter` / `Esc`） |
| `⌘+`（`⌘=`）、`⌘-`、`⌘0` | 放大、縮小、重設終端機字體大小（亦支援觸控板雙指捏合縮放） |
| `⌘K` | 清除目前分頁的 scrollback 歷史紀錄 |
| `⌘C`、`⌘V` | 複製選取文字／貼上剪貼簿（支援中文注音鍵位對應及 Claude Code `! <cmd>` 智慧展開貼上；剪貼簿只有圖片時，Claude Code 會自行讀入圖片，Codex 需改用 `⌃V`） |

對話框開著時這些視窗快捷鍵不作用（`⌘C`/`⌘V` 在搜尋列開啟時亦交給搜尋輸入框）。游標在側欄篩選欄位時，導覽快捷鍵同樣作用。

### 滑鼠與觸控板操作

| 操作 | 行為 |
|---|---|
| **左鍵拖曳** | 本地選取文字（0 px slop 即時錨定；拖出上下邊緣自動捲動 scrollback） |
| **連點兩下／三下** | 選取單字／完整邏輯行（含 `WRAPLINE` 換行） |
| **Claude Code 與 `?1000h` Click 模式** | `ClickOrSelect`：拖曳（> 3 px 或跨格）優先轉為本地文字選取，單純點擊則傳送 SGR Press+Release 給程式 |
| **`Option` 或 `Shift` + 拖曳** | 在啟用 `?1002h`/`?1003h` 滑鼠回報的 TUI 中強制進行本地選取；`Option` + 滾輪強制捲動本地 scrollback |
| **`⌘+Click`** | 開啟 `http(s)://` URL、檔案路徑（`path`、`path:line`、`path:line:col`、`file://`），或展開並貼上 Claude Code `! <cmd>` 指令區塊。以按下時指到的內容為準；直接點擊不會開啟；被程式自行斷行、只讀得到一部分的網址不會開啟。開啟失敗時終端機底部會顯示訊息列，可複製網址或路徑，8 秒後自動收起。程式自己標示的連結（OSC 8）若文字與網址不同，按住 `⌘` 會在下方顯示實際目的地，`⌘+Click` 開啟的就是顯示的內容。按住 `⌘` 時，指標下會開啟的網址或檔案整段加底線（含換行後的每一列），指標變成手形；放開 `⌘`、指標離開或視窗失去焦點就消失 |
| **浮動 `▷`／`❐` 按鈕** | 只在 `! <cmd>` 指令建議右側顯示。滑鼠移到執行（`▷`）或複製（`❐`）按鈕時，整條指令連同續行會淡淡反白，移開就恢復。按住期間若指令或位置變動，放開時會取消點擊。操作後焦點留在終端機。已送出、執行中及排隊中的指令列不顯示按鈕。 |
| **雙指捏合** | 動態調整終端機字體大小（`9.0`–`28.0` px） |

設計稿在 Claude Design 畫布「Rusterm Design」：https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Main-inspector （匯出檔為 `design/main-window.html`，截圖 `design/main-window.png`）。此畫面移植自 Stitch 專案「Hangar Design」（`projects/1243902359836146073`），該專案只作參考，不再更新。

## 字型

`assets/fonts/` 裡的字型編進執行檔，授權是 SIL Open Font License 1.1（授權全文在字型旁邊的 `*-OFL.txt`）。

- `JetBrainsMono-Regular.ttf`、`JetBrainsMono-Bold.ttf`：
  [JetBrains/JetBrainsMono](https://github.com/JetBrains/JetBrainsMono)，commit
  `19371302b95d218af43299bce79ddbddd0bc364d`。
- `RobotoFlex-Regular.ttf`、`RobotoFlex-Medium.ttf`：**修改過的版本**。原始檔是
  [google/fonts](https://github.com/google/fonts) `ofl/robotoflex` 的可變字型，commit
  `97b86ff6f36da243cc5de16185f9e82eebec2970`，sha256
  `9b523f7d82593df0107173849ebb8c817471a1df4b4fb2c3cbf40cfd810c8281`。用 fontTools 4.66.1 把它固定在
  字重 400 和 500，其他軸維持預設值；字型名稱沒有改。產生的兩個檔案的 sha256：

  - `RobotoFlex-Regular.ttf`：`f71bf5b6a8e603312859347d885a08bd00269903ee2ede675da544c2c553a9e8`
  - `RobotoFlex-Medium.ttf`：`3e680894abc3ac2b018d4d2b42d25c56ecc9dbc8c7b0d0a1b590376d2cf171f1`

  把原始檔存成 `RobotoFlex.ttf` 後執行：

  ```sh
  fonttools varLib.instancer --static --no-recalc-timestamp -o RobotoFlex-Regular.ttf RobotoFlex.ttf wght=400
  fonttools varLib.instancer --static --no-recalc-timestamp -o RobotoFlex-Medium.ttf RobotoFlex.ttf wght=500
  ```

## Daily-Driver 安裝與執行

### 正式版、測試版與本機 DMG

| 用途 | 固定安裝路徑 | 指令 | macOS 識別碼 |
| --- | --- | --- | --- |
| 正式版 | `~/Applications/Rusterm.app` | `rusterm` | `com.faberline.rusterm` |
| 測試版 | `~/Applications/Rusterm Preview.app` | `rusterm-preview` | `com.faberline.rusterm.preview` |

- 執行 `./scripts/bundle-app.sh --app-only` 更新正式版；App 內附配對的 Rush，不改 `~/.local/bin/rush`。需要測試版本時，執行 `./scripts/bundle-app.sh --preview`。重複建置同一版本會更新相同位置。
- 兩個版本各自使用 `~/Library/Application Support/` 下的 `rusterm/` 和 `rusterm-preview/`，以及各自的控制 socket、PTY 服務和 Rush 執行目錄。兩邊的 Default 都沿用本機的 `~/.claude/`。
- 發行用的 DMG 由 GitHub Actions 建置：推送標籤 `v<版本>` 後，workflow `dmg` 會打包、檢查，並放到草稿 release，由使用者發佈。App 是 ad-hoc 簽章且未經公證，所以下載後第一次開啟會被 Gatekeeper 擋下，更新後 macOS 也可能重新詢問隱私權限。發行用的簽章設定在 `.github/workflows/dmg.yml` 開頭的 `RUSTERM_SIGN_IDENTITY`。步驟見[在 GitHub 上打包 DMG](docs/release-dmg.md)。以下是在本機打包的方式。
- 執行 `./scripts/package-dmg.sh` 封裝已安裝的正式版，或加上 `--preview` 封裝測試版。DMG 和它的 `.sha256` 會放在 `target/release/`（可用 `RUSTERM_DMG_DIR` 改變），只包含 App 和 Applications 捷徑；App 內有配對的 Rush 與授權文字，沒有的舊 App 不會被打包。`rusterm` 指令不在 DMG 裡（#213）。
- 已安裝的 Rusterm 用 `rusterm update` 換成最新發行版（`--check` 只查詢）。用 DMG 安裝、`PATH` 上還沒有 `rusterm` 時，第一次輸入 `/Applications/Rusterm.app/Contents/MacOS/rusterm update`。見 [docs/update.md](docs/update.md)。
- 只想打包、不想安裝時，可用 `./scripts/bundle-app.sh --stage-dir <暫存目錄>`，再將 App 路徑傳給 `./scripts/package-dmg.sh`。測試版兩步都加上 `--preview`。備份建議保存為 ZIP，避免 macOS 把每份備份當成可啟動的 App。

建立 DMG 和本機簽章（固定身分或 ad hoc）不需要加入 Apple Developer Program。透過網路下載時，macOS 可能阻擋未經公證的程式。若要對外發行並通過 Gatekeeper 的標準檢查，需用 Developer ID Application 憑證簽署並完成 Apple 公證。

### 打包並安裝 `Rusterm.app`、`rush` 與 `rusterm` CLI

執行 `scripts/bundle-app.sh` 可建置並原子安裝日常使用所需的完整環境：

```sh
./scripts/bundle-app.sh
```

它會依序完成：
1. 依根目錄的 `rush.pair` 把配對的 Rush commit 保存到 `~/Library/Caches/rusterm/rush/rush.git`，在 `~/Library/Caches/rusterm/rush/work/rush` 建立新的工作目錄，核對標籤、commit 與乾淨狀態後，以 `--locked` 編譯並安裝 `~/.local/bin/rush`（`--release`，target 目錄預設 `/tmp/cargo-target/rush-for-<repo>-<name>`，見下方「每個 checkout 各自的 target 目錄」），並以簽章身分簽章（見下方「簽章身分」）。不需要另外準備 Rush checkout。細節見[配對的 Rush 版本](docs/rush-upgrade.md)。
2. 編譯 `rusterm`、產生高解析度 `AppIcon.icns`，並組裝 `~/Applications/Rusterm.app`（`com.faberline.rusterm`，向 LaunchServices 註冊），並以同一個簽章身分簽章。
3. 建立 CLI symlink：`~/.local/bin/rusterm -> ~/Applications/Rusterm.app/Contents/MacOS/rusterm`。

常用選項與環境變數：`--skip-build`（直接打包既有 release binary）、`--icon-only <path>`（僅產生 `.icns`）、`--print-target-dirs`（只印出這個 checkout 的 target 目錄，不編譯）、`--prepare-rush`（只抓取並核對配對的 Rush 原始碼，印出資料夾，不編譯）、`RUSH_DIR` / `RUSH_SHA`（開發用覆寫，輸出會說明配對已被覆寫）、`--print-sign-identity`（只印出將使用的簽章身分，或 `adhoc`，不編譯）、`--sign-only <path> [--identifier <id>]`（只以目前的簽章身分簽章指定的 app 或 binary，不編譯；`--identifier` 固定 code identifier）、`RUSTERM_SIGN_IDENTITY`（覆寫簽章身分名稱）、`CARGO_OFFLINE=1`、`CARGO_BUILD_JOBS=2`。

#### 簽章身分（保留 macOS 權限）

macOS 把隱私權限（桌面、文件、下載項目等資料夾的存取、通知等，即 TCC）綁在 app 的 designated requirement 上。Ad-hoc 簽章（`codesign --sign -`）沒有憑證，它的 designated requirement 就是 cdhash，而 cdhash 每次建置都會改變，所以每次重新建置並安裝後，macOS 都會把 Rusterm 當成新的 app，重新詢問權限。Rusterm 分頁中執行的程式都算作 Rusterm 的權限，所以重新啟動後若有很多分頁被還原，對話框會一再出現。

有固定的簽章身分時，designated requirement 會改為「bundle id 加上憑證」，重新建置後不會改變，已授予的權限會保留。

- 預設身分名稱是 `Rusterm Local Signing`，可用 `RUSTERM_SIGN_IDENTITY` 覆寫。0.9.1 及更早版本的預設名稱不同（#458）：鑰匙圈只有舊名稱時，腳本用 ad-hoc 簽章並說明；建立一次新身分，或用 `RUSTERM_SIGN_IDENTITY` 指定舊名稱。腳本不會刪除舊的憑證。
- `scripts/bundle-app.sh` 會以 `security find-identity -v -p codesigning` 查詢身分。找到時以 `codesign --force --deep --sign "<身分>"` 簽章 `Rusterm.app` 與 `~/.local/bin/rush`；找不到時改用 ad-hoc 簽章，並印出一行警告。
- 執行 `./scripts/bundle-app.sh --print-sign-identity` 可查看將使用的身分（找不到時印出 `adhoc`）。

**一次性設定**（只需做一次；安裝腳本不會自動建立憑證）：

```sh
./scripts/create-signing-identity.sh
```

腳本會在暫存資料夾產生自簽的 code-signing 憑證，匯入登入鑰匙圈（`login.keychain-db`），並把它設為信任 code signing。金鑰與憑證不會寫入這個 repo，暫存資料夾在結束時刪除。完成後執行 `security find-identity -v -p codesigning`，應能看到 `Rusterm Local Signing`。

- 腳本使用 `openssl`（取 `PATH` 上的第一個；可用 `RUSTERM_OPENSSL` 指定），並明確指定 PKCS#12 的舊式 PBE 與 SHA-1 MAC 參數。Homebrew 的 OpenSSL 3 預設值會被 macOS `security import` 拒絕（"MAC verification failed"），所以不依賴預設值。
- 若同名的憑證已在鑰匙圈中但不是有效身分（例如上次信任步驟被取消），腳本**不會再匯入**，只會重做信任步驟。若同名憑證有兩張以上，腳本會停止並請你手動刪除多出的那一張（腳本不會替你刪除）。
- 重複執行是安全的：已有有效身分時直接結束。

**設定過程中你會看到的提示**：

1. **信任對話框**：信任憑證時，macOS 可能跳出對話框或要求輸入登入密碼。請確認。
2. **第一次簽章時的鑰匙圈提示**：`codesign` 第一次使用金鑰時，會出現「codesign 想要使用鑰匙圈中的私密金鑰」之類的對話框。請選 **「一律允許」（Always Allow）**；只按「允許」的話，每次建置都會再問一次。
3. **第一次以新身分安裝後的權限提示**：舊的 ad-hoc 簽章與新身分的 designated requirement 不同，所以第一次改用這個身分安裝時，macOS 會再詢問一次資料夾與通知權限。之後的重新建置與安裝就會保留。

另外，`rush` 固定使用 identifier `com.faberline.rush`，不會因為暫存檔名而改變 designated requirement。若要換成其他身分，設定 `RUSTERM_SIGN_IDENTITY` 即可。這不是 Developer ID 簽章，也不做 notarization。

#### 每個 checkout 各自的 target 目錄

主 checkout 與每個 linked worktree 各用自己的目錄，同時建置時不會互相等待同一把 Cargo lock，也不會把別的分支的 binary 打包進來：

- `<name>`：主 checkout 是 `main`；linked worktree 是該 worktree 的資料夾名稱。
- `<repo>`：主 checkout 的資料夾名稱（即使在 worktree 執行，也取自 git 的 common dir）。
- rusterm：`/tmp/cargo-target/<repo>-<name>`，例如主 checkout 是 `/tmp/cargo-target/rusterm-main`。
- rush：`/tmp/cargo-target/rush-for-<repo>-<name>`，每個 rusterm checkout 一個目錄。
- 環境變數 `RUSTERM_TARGET_DIR` 與 `RUSH_TARGET_DIR` 仍可覆寫預設值。

執行 `./scripts/bundle-app.sh --print-target-dirs` 可查看目前 checkout 的兩個目錄。

腳本會安裝建置目錄裡的程式，所以建置前會檢查這兩個目錄：目錄本身必須屬於目前的使用者，路徑上的每一層都不能讓其他帳號改寫或替換（`/tmp` 這類有 sticky bit 的目錄除外）。路徑上的每個 symlink、`release/` 子目錄與 `--stage-dir` 也做同樣的檢查。要編譯時，Cargo 的中間產物目錄（`build.build-dir`，由 `cargo metadata` 的 `build_directory` 取得）同樣要通過檢查；`--skip-build` 不編譯，不檢查它。不符合時腳本會停止並指出是哪一層。

> **Apple Silicon 安裝注意事項**：原地覆寫既有執行檔會讓 macOS vnode / AMFI 快取到舊簽章而造成啟動失敗（`SIGKILL`）。因此更新 `~/.local/bin/rush` 與 `Rusterm.app/Contents/MacOS/rusterm` 時，必須先複製到同目錄的暫存檔以取得**全新的 inode**、再 `mv -f` 原子替換，最後簽章（找到簽章身分時為 `codesign --force --sign "<身分>"`，對 `Rusterm.app` 則加上 `--deep`；找不到時為 ad-hoc `--sign -`，見上方「簽章身分」）。`scripts/bundle-app.sh` 已自動處理這個流程，順序是先產生全新 inode、再簽章。

### 開發模式直接執行

```sh
export PATH="$HOME/.cargo/bin:$PATH"
cargo run
```

若 Cargo 的 `build.build-dir` 已依 checkout 設定，`cargo build`、`cargo test` 與 `cargo run` 不需要 `--target-dir`，中間產物會自動放在每個 checkout 各自的目錄。需要指定最終輸出目錄時（例如 `cargo doc`，或 Cargo 1.91 之前的版本），請使用該 checkout 自己的目錄：

```sh
CARGO_TARGET_DIR=/tmp/cargo-target/rusterm-<worktree 或 main 名稱> cargo doc
```

第一次建置要抓取 Weave、Surface 和 jet-bridge。三個都是 public repo，Cargo 用 HTTPS 抓取，不需要登入。

## CI 與工具鏈

`.github/workflows/ci.yml` 在 pull request、`main` 的每次 push 和手動啟動時執行 `linux`、`files` → `lint` → `test-workspace` → `gate`，
依照 [CI standard](https://github.com/faberline/aw/blob/main/docs/standards/ci.md)。
草稿 pull request 與只改文件的 pull request 不使用 macOS runner；標為 ready 才會執行全部測試。規則、手動啟動的方式與例外見 [docs/ci.md](docs/ci.md)。
`linux` 跑 fmt 和舊名稱檢查，`lint` 跑 clippy，`test-workspace` 分兩組同時跑全部測試（`scripts/test-part.sh 1` 和 `2`，合起來等於 `cargo test --workspace --locked`）；沒有覆蓋率門檻。
新的測試檔自動歸到第二組。兩組的時間差很多時，調整腳本裡第一組的清單。

- 工具鏈版本固定在 `rust-toolchain.toml`，和 `ci.yml` 裡的 `toolchain:` 要一致。只有 rustup 的 `cargo` 會讀這個檔案；
  `PATH` 上先找到別的 `cargo`（例如 Homebrew）時，版本會不同，而且不會有任何提示。
- rusterm 用到只有 macOS 才有的系統呼叫，無法在 Linux 上編譯，所以 `lint` 和 `test-workspace` 在 `macos-26`
  runner 上執行，其他 job 在 Linux。macOS runner 很少，也比 Linux 貴很多。

## 截圖與自動操作

以 `devtools` feature 建置，並讓 `SURFACE_DEVTOOLS_SESSION` 指向一個還不存在的檔案。
app 會在 loopback 提供 Surface devtools protocol（`Page.screenshot`、`Action.activate`、`Action.fill`）。

```sh
SURFACE_DEVTOOLS_SESSION=/tmp/rusterm.session CARGO_BUILD_JOBS=2 cap cargo run --features devtools
```
