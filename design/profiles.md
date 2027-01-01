# Profile、Workspace 與 Claude Code

核准的設計是 Claude Design canvas [Rusterm Design](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy) 的 **Current: Profiles** 頁（2026-12-19 核准；2026-12-21 以前叫 Profiles，當時同頁的 daemon、重新啟動和啟動畫面已移到 **Current: App lifecycle**）。Profile settings 的三個代理登入檢查與新版版面（#518 第 1 個 PR）採用擁有者於 2026-12-31 核准的第 4 版設計（branch `wip/20261231-design-0100`，commit `b465b64`，`design/next-0.10.0/profile-518.html`，SHA-256 `45e87613504da83fb91f3353cdec326f2a9b34f466210d9812673d88f591b317`）；第 4 版尚未放上 Folio，Folio 上仍是第 1 版（`design-rusterm-profile-518`）。實作位於 [agent_signin.rs](../src/agent_signin.rs)、[profile_view.rs](../src/profile_view.rs)、[view.rs](../src/view.rs)、[dialog.rs](../src/dialog.rs) 和 [daemon_upgrade.rs](../src/daemon_upgrade.rs)。這些互動是 Rusterm 的產品選擇。

## 側欄與導覽

| 區域 | 內容 | 行為 |
| --- | --- | --- |
| 固定頂部 | Profile、篩選、排序、新增 Workspace | 一個或至少三個 Profile 時顯示選單。兩個短名稱用單選分段按鈕，旁邊的 `⋮` 開啟管理選單。名稱過長改用選單。選單按鈕上其他 Profile 的等待數寫成 `Work · others: 1 waiting`，避免誤認為目前 Profile 的。鍵盤：選單用上下鍵移動（頭尾循環）、Enter 選取；兩段按鈕用左右鍵移動、Enter 選取。 |
| 可捲動中段 | 釘選與一般 Workspace | 預設每列 50 px，Compact 每列 32 px。捲輪和觸控板只移動清單。鍵盤選取會帶入目前列。 |
| 固定底部 | Pipelines、Settings 等工具 | 列數增加時仍可直接操作。 |
| 分頁資訊 | 自訂 Profile 與登入方式 | 顯示例如 `Work · OAuth`。分頁的登入方式不是 Profile 的預設值時，顯示琥珀色的 `Work · API Key · not default`。按一下進入 Profile settings。 |

`⌘J` 在本 Profile 的工作區之間循環。只有 `⌘⇧J` 會跨 Profile 找下一個等待中的分頁。`⌘P`、`⌘1–9`、`⌘⇧T` 都以目前 Profile 為範圍。其他 Profile 的待處理數字顯示在切換器。通知只揭露 Profile 名稱與狀態，隱藏資料夾、分支、問題和任務摘要。

## 新增與登入

1. 按 Profile 選單的 **Add profile…**，輸入 1 至 48 個字元的名稱。去除前後空白後，名稱不分大小寫且必須唯一。
2. 按 **Create profile** 建立獨立的空白工作區清單。Profile settings 可以稍後再開。在空白畫面可選 **Claude Code settings**、**New workspace** 或 **Copy workspaces…**。
3. 選擇一種或兩種登入方式。分段按鈕只決定新分頁的預設值。

| 選項 | 操作 | 成功與失敗 |
| --- | --- | --- |
| Claude Code OAuth | 按 **Sign in**，在獨立終端完成 `claude auth login`。可按 **Cancel** 或 `⌘W` 中止。 | 終端結束或取消後都重新執行 `claude auth status --json`，由新的檢查決定狀態，不看登入程序的結束碼。 |
| `agy`（全 Mac 共用） | 按 **Sign in**，在獨立終端完成 `agy login`。標題註明 `this Mac`，有兩個以上 Profile 時標示 `For all profiles`。 | 終端結束或取消後重新執行 `agy login --status`，由新的檢查決定狀態。沒有 **Sign out**，已登入時 **Sign in** 停用。 |
| Codex（全 Mac 共用） | 按 **Sign in**，在獨立終端完成 `codex login`。標題註明 `this Mac`，有兩個以上 Profile 時標示 `For all profiles`。 | 終端結束或取消後重新執行 `codex login status`，由新的檢查決定狀態。沒有 **Sign out**，已登入時 **Sign in** 停用。 |
| Anthropic API key | **Add or replace…** 開啟 macOS 安全輸入框，再按 **Verify & Save**。 | 以官方 Models API 驗證。成功後存入該 Profile 的鑰匙圈項目。失敗保留舊值。 |
| 分頁覆寫 | **New tabs** 分段按鈕與 **New tab with…** 併成一列（有工作區時顯示）；也可右鍵按分頁列的 `+` 選 **OAuth** 或 **API Key**。 | 一個分頁只綁定一種來源。預設值改變、復原或重啟時沿用原綁定。來源不符時啟動器會顯示錯誤。 |

登入終端不會加入分頁、復原清單、控制介面或磁碟快照，一次只開一個。Default 沿用 `~/.claude`。每個新增的 Profile 使用 `~/.rusterm/profiles/<id>/claude`。同一 Profile 的兩種 Claude Code 登入方式共用設定和歷史，不再另顯示說明文字。要分隔個人與公司歷史，請使用不同 Profile。`agy` 與 Codex 目前使用這台 Mac 的帳號，由所有 Profile 共用。API key 僅在受管理的 Claude 啟動中透過 `apiKeyHelper` 取用，設定檔不包含 key。切換 Profile 不會停止其他 Profile 的工作。

## 登入狀態

對話框寬度上限 `528 px`，高度上限 `570 px`。有兩個以上 Profile 時，`Default` 的 **Copy workspaces…** 移到名稱同一列；只有一個 Profile 時不顯示。打開設定時在背景同時檢查三個代理（各一條執行緒，逾時 12 秒），不阻塞畫面，也不會因重繪或從子頁返回而重複檢查；只有明確關閉重開、按 **Check login**，或登入終端結束／取消後才會重查。較早發出的檢查不會覆寫較新的狀態。

檢查與登入共用同一個程式搜尋順序：`~/.local/bin`、`/opt/homebrew/bin`、`/usr/local/bin`，再查 App 的 `PATH`。`HOME` 與 `CODEX_HOME` 沿用 App 擁有的環境。檢查輸出（例如 `agy` 的電子郵件或 Codex 的 API key 片段）轉成狀態後立即丟棄，不顯示、不記錄、不存檔。

| 狀態文字 | 色點 | 意義與按鈕 |
| --- | --- | --- |
| `… · Signed in` | 綠 | 結束碼 0 且輸出符合預期。Claude 的 `authMethod` 或 `configDirectory` 不符時改列為 `Not known`。`agy`／Codex 的 **Sign in** 停用。 |
| `… · Not signed in` | 琥珀 | 只有明確的完整實測回答才算未登入：`claude` JSON 為 `loggedIn: false`、`agy` 為 `Error: not signed in; run 'agy login' to sign in`、`codex` 為 `Not logged in`；stdout 與 stderr 互相矛盾時改列為 `Not known`。Claude **Sign out** 停用。兩個以上 Profile 時，`agy`／Codex 下方顯示 `Signs in for all profiles`。 |
| `… · Program not found` | 紅 | 找不到可執行檔。下方顯示 `Install <cmd> or add it to PATH.`，**Sign in** 停用。 |
| `… · Not known` | 琥珀 | 逾時、啟動失敗、離線（例如 `agy` 斷網時結束碼也是 1）、無法理解的輸出，或 Claude 驗證方式／資料夾不符。下方顯示 `No clear answer. Check the network.`（不符時顯示 `Authentication differs from this tab.` 並在底部保留完整說明）。**Sign in** 可按但非主按鈕。 |
| `… · Checking…` | 藍 | 該代理背景檢查中，該列按鈕停用；其他列仍可操作。 |
| `API key · Verified`、`API key` | 綠／灰 | 這個視窗已驗證／尚未驗證 key。確定沒有 key 時 **Remove key** 停用。 |

預設方式還不能用時，**New tabs** 顯示琥珀色的 `needs setup`。移除 Profile 的確認按鈕是紅色。底部的訊息與 **Close** 併成一行。Auto-Ask Nudge 改成單列（右側分段按鈕寬 `226 px`、高 `30 px`），`570 px` 高度下不用捲動即可看到。登入畫面在視窗控制鈕下方保留空間。

## 登入檢查的限制

- 從 Finder 啟動的 App 只看得到系統給它的 `PATH` 與 `CODEX_HOME`。只在使用者 shell 設定檔（例如 `.zshrc`）調整的 `PATH` 或 `CODEX_HOME`，App 與登入檢查不會知道。
- Claude Code 與 Codex 離線時仍可能回報已登入，所以 `Signed in` 只代表本機存有登入資訊，不保證伺服器仍接受。
- 檢查範圍為「這台 Mac 現在的帳號」；各 Profile 獨立的 `agy`／Codex 帳號屬於後續工作（#427、#536）。
- 檢查程式與執行緒的架構說明見 [docs/architecture.md](../docs/architecture.md)。

## 更新時舊的 rustermd 還在

顯示舊 daemon 的分頁數、**Close window**（不停止任何東西）和 **Stop all and update…**。確認框寫出有 Claude session ID 可續接的分頁數；其他分頁是否在執行 Claude 無從得知，直接寫明。查不到的數字不顯示。見[升級步驟](../docs/upgrading-to-profiles.md)。

## 管理和繼承

- **Copy workspaces…** 可切換來源、篩選並全選。依實際資料夾去重，複製名稱、路徑、釘選、分頁排序、worktree 位置與工作區層的功能設定。新分頁使用目的 Profile 的預設登入。共用路徑會共用檔案修改。
- Auto-Ask 的優先順序為 Tab → Workspace → Profile → App。前三層都能選 Inherit、On、Off。App 只有 On、Off。詳見 [Auto-Ask](../docs/auto-nudge.md)。
- **Rename** 保留 ID。**Remove profile** 需要再次確認。有執行中的終端、暫存程序或未完成的 Pipeline 時先阻擋。移除保留 Claude 檔案和鑰匙圈項目。Default 無法改名或移除。
- **Workspace settings → Worktree location** 的 Grouped 預設建立 `spec-platform/main-wt/wt-probe`。選 Alongside 則建立 `spec-platform/wt-probe`。既有目錄必須是同一 repo 註冊的 linked worktree，且符合指定分支。Workspace settings 在選項下方顯示 `New worktree: …/<name>`（資料夾不是 repository 時不顯示）。

## 職位預設（Roles）

在 Profile settings 的 Auto-Ask Nudge 下方，依設計順序顯示四個職位：**Console**、**Planner**、**Worker**、**Reviewer**（`AgentRole::ALL` 的順序維持供 CLI 與既有測試使用）。每一列包含 `Agent`、`Model`、`Effort` 三個連動選擇器（欄寬 `62 / 112 / rest / 104 px`，間距 `8 px`），只影響新分頁，不影響執行中的分頁。只有 **Reviewer** 顯示 `can still write files`（對應 #515）。

所有選項與檢查都直接來自 [agent_catalog.rs](../src/agent_catalog.rs)（`visible_models()` 決定清單，`find_model()` 判斷已存名稱是否已知），UI 不維護代理／模型／強度對照表。

| 狀態 | 邊框與文字 | 行為與按鈕 |
| --- | --- | --- |
| 一般／檢查中 | 無警示邊框 | 沒有提醒；Codex 選用 `persistent` 且無錯誤時，副標右側顯示 `persistent: messages wait in the queue`（#510）。 |
| 未登入 | 琥珀色邊框 | `<代理>: not signed in`（`agy`／Codex 加註 `on this Mac`），附 `Sign in` 小按鈕。 |
| 找不到程式／狀態不明 | 紅／琥珀色邊框 | `<代理>: program not found` 或 `<代理>: sign-in not known`，附 `Check login` 小按鈕。 |
| 自訂 Profile 使用 API key | 依 key 決定 | Claude Code 職位只看 API key：已驗證或尚未檢查都不提醒；確定缺少或錯誤時顯示警告，按鈕執行與 **Add or replace…** 相同的操作；找不到程式仍照常顯示。 |
| 清單外模型 | 琥珀色邊框 | `Not in the list of <代理>. Kept as it is, unverified.`；強度選項為該代理清單中所有出現過的強度。 |
| 不支援的已存強度 | 紅色邊框 | 只在清單為最新時標示：`Kept as it is, but <模型> has only …`；保留原值，不自動覆寫。無強度或未知強度的模型，新選擇時不寫入強度並停用選擇器；若已存值有強度，則保留原值並允許改回 `Default`。 |
| 清單離線／過期／不存在 | 頂部單行琥珀色提醒與 `Retry` | 離線顯示清單日期（不同日期同時列出），無清單顯示 `No model list of <代理>. Names are unverified.`；過期清單不把組合標示為錯誤；找不到程式的代理不重複顯示清單提醒。 |
| 單一職位無法讀取／未知代理 | 紅色邊框 | 顯示原始 agent（若有），停用 Model 與 Effort，顯示 `Kept as it is. Choose an agent to replace it.`。 |
| 整個 `roles` 不是物件 | 頂部單行紅色提醒 | `The saved roles cannot be read. Kept as they are.`，所有選擇器停用，不提供重置按鈕（CLI 可用 `rusterm profile roles reset`）。 |

清單與更新行為：

- 打開設定時在背景對 `agy` 與 Codex 執行 `load(..., false)`；按 **Retry** 或模型選單內的 **Refresh list** 執行 `load(..., true)`；登入檢查回報 `Signed in` 且該代理清單有警告時會自動再載入一次。每個代理同時只跑一個載入，舊的回覆不會覆寫新的狀態。
- 清單查詢共用登入檢查的搜尋資料夾；沒有任何資料夾時 `PATH` 設為 `None`，避免把空 `PATH` 當成目前資料夾。
- 載入、重試、檢查與登入／登出都不會自動寫入設定檔；只有使用者選擇時才透過 `RoleDefaults::set` 寫入該職位並保留未知欄位。切換成新代理時寫入第一個可見模型與 `high`（若支援，否則預設強度或無）；切換成新模型時保留強度（但無強度或未知強度的模型寫為無）。
- 下拉選單直接展開在該職位下方（一次只開一個，離開頁面或按 `Esc` 先收合選單並把焦點還給原選擇器，第二次 `Esc` 才關閉對話框）。對話框開啟時焦點仍在 `Close`。模型選單含搜尋／自訂輸入框（`Use “…”`）、`n of m models` 與 `Refresh list`。
- 底部沒有其他訊息時顯示 `Defaults for new tabs. Any agent can take any role.`；變更後顯示 `Applies to new tabs only.`。
- 控制介面透過 `profile.roles` 修改職位時，已開啟的設定視窗會立即反映新值。

限制：

- 對話框寬度在 `420 px` 窄視窗下 `Model` 欄會縮窄（例如 `Opus` 裁切），且 `New tab with…`／`Auto-Ask Nudge` 沿用既有版面寬度。
- `agent_catalog::load` 未接受取消旗標，關閉對話框後以 generation 丟棄逾時前傳回的舊結果，細節見 [docs/architecture.md](../docs/architecture.md)。

## 驗收

[介面測試](../tests/profiles.rs) 覆蓋 20、50、100 個 Workspace，視窗高度 420、570、720 px，包含頂底固定、首尾列可達、切換密度和跨 Profile 跳轉。[職位介面測試](../tests/profile_roles_view.rs) 覆蓋四個職位變更與未知欄位保留、`profile.roles` 同步、慢速清單不阻塞、鍵盤順序／`Esc`／焦點還原／捲動與各視窗尺寸。[登入檢查測試](../tests/signin_check.rs) 用隔離目錄與替身腳本驗證三個代理的五種狀態、逾時、隱私、並行不阻塞、舊結果丟棄、取消／結束碼 0 後重查、共用品質、高度與 Auto-Ask Nudge 免捲動。[控制介面測試](../tests/control.rs) 用隔離目錄和測試 CLI 驗證取消、登入、重啟與錯誤處理。真實 OAuth 與鑰匙圈授權提示需要在具備測試帳號的 macOS 互動環境驗收。
