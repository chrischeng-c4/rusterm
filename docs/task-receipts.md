# 任務交件證據與可關閉工作分頁清單（#503）

> **狀態**：業主已核准正式 Folio 設計 `design-rusterm-task-receipts-503` v1（參考修訂 `28c3130e`，2026-12-29）；目前進行獨立模組深化與共用指令層 TDD（不改動主入口與真實分頁）。
> **所屬工單**：#503（Part of #241）。相關工單：#499（工作區主控台）、#501（Tab Inspector）、#502（信箱與共用底層儲存）、#217（未啟動／延後恢復分頁）。

---

## 1. 範圍與明確界線

1. **多 Agent 共用任務與交件證據**：Claude Code、Codex、Antigravity 共用同一套指派、交件、阻塞回報、主控退回／核准、過期與重試去重規則。
2. **人工確認的「可關閉工作分頁」清單**：由人檢視、主動勾選並確認後才執行軟關閉；關閉前對即時狀態與 20 筆可復原上限再檢查一次，不符者於最後一步拒絕。
3. **明確不做**：
   - 無自動關閉、無強制關閉（禁止 `force: true`）。
   - 不延伸睡眠／自動恢復（#241 另案處理）。
   - 不刪除 worktree、分支或檔案。
   - 不由另一個 agent 讀取終端輸出判斷是否完成。
   - 不爭用右側 `#501` Tab Inspector 主視圖。
   - 不將回合結束、OSC 7501 `Done`、信箱送達／已讀狀態或已關閉 issue 視為交件或核准。
   - 不保存或顯示終端機畫面文字、輸入草稿、待答題目／答案、權限提示或憑證。

---

## 2. 儲存方向（與 `#502` 共用底層，分開資料表與生命週期）

> **現狀與規劃界線**：`#502` 已提供 `rusterm::local_store` 底層模組；**`#503` 目前仍為獨立 `MemoryStore`（尚未接線至資料庫）**。本節記載下一階段整合契約，不代表已完成接線。

### 2.1 分區、隔離與基本不變量
- `#503` 與 `#502` **共用底層框架但嚴格分開資源與生命週期**：獨立 DB 檔案、獨立鎖檔、獨立 schema format marker、獨立 schema 與通知 bell；信箱送達／已讀／清除均不影響任務交件與驗收。
- **ID 唯一性與路由邊界**：任務、交件、決定 ID 皆於 `profile_id` 內嚴格唯一，**拒絕重複 ID 覆蓋**（`DuplicateId`）；`workspace_key` 用於路由與授權驗證，絕不因不同 `workspace_key` 而允許覆蓋同 `profile_id` 下的既有 ID。
- **先認呼叫者身分再查重**；去重鍵按 `(profile_id, workspace_key, caller_tab_id, op_kind, idempotency_key)` 分區，並驗證 `response_json` 綁定與 canonical request SHA-256 指紋。
- **原子性與一致性**：版本檢查、去重與寫入在同一原子交易內完成，commit 前任一步失敗即完整回滾；每次評估先驗證快照一致性（例如 `Accepted` 狀態必對應實際 `Accept` 決定、主控與版本一致、無懸空參照），資料不可用、損壞或不一致時**整批保留（0 筆可關閉）**。
- 保留全部任務的 `Accepted` 與人工決定；未核准、失效、損壞或不確定者保守阻擋，禁止跳過歷史驗收。
- **避免整檔無界複製與第一版讀取上限**：現行 `ReceiptStore` 介面仍讀取整個邏輯 `StoreSnapshot`（**尚未支援依任務窄讀**，最小分區讀列為後續工作）。第一版 SQL adapter 須明確限制每個分區各類列數、總快照 bytes 與單列大小（具體上限待實測訂定，不預先寫死）；SQL 讀取必須先以 `LIMIT`／計數與 byte 長度檢查確認未超限後才載入記憶體，超限即保守保留並回傳錯誤；寫入僅寫回**實際異動的列**，不做整檔複製備份。錯誤訊息明確分類，不揭露終端文字、憑證、URL 或私有內容。

### 2.2 對接 `rusterm::local_store` 之領域交易契約
採用 `StoreSpec`、`StoreHandle::{init_new, open_existing, with_lock_and_deadline}`、`LockedStoreSession::{inspect, run_tx_reconcile}`、`SqlEngine::{query, execute}` 與 `StoreError::{OutcomeUnknown, PostCommit}`；階段 B 禁用 `with_engine_checked_with_wait`。

- **寫入路徑（`with_lock_and_deadline` → `run_tx_reconcile`）**：
  1. 僅於首次成功讀取並驗證 base 快照一致性的 **SQL tx callback 內**執行並消耗一次 domain `FnOnce`（損壞直接回 `StoreCorrupt`，不執行 callback）。
  2. 外層私有 `Option`/`RefCell` 狀態僅持有結果值 `T` 與待重放的 `staged rows`（SQL callback 只回傳 `()`，`T` **不需 `Clone`**）。
  3. **Commit 前即時授權守護（規劃 `with_write_tx_checked(stage, recheck)`）**：`#502` 的 `LockedStoreSession::run_tx_reconcile_with_observer` 其 `before_commit` 僅於**第一次 `COMMIT` 前**呼叫；因此規劃於 `with_write_tx_checked(stage, recheck)` 內依嚴格 **`store -> owner`** 順序取得同一個終端擁有端鎖，按當前 live 證據核對（`daemon_reachable`、當下 `workspace_console_tab_id`、`server_work_root`、`tab_reopen_epoch`、`active_task_generation`、`live_instance` 與 `input_seq`），並**持鎖跨越 `COMMIT` 重試直到結束**（`commit`／`rollback`／`OutcomeUnknown`）；禁止 `recheck` 內逆向取得 `store` 鎖。
  4. **Busy 次數與重放語意**：若 Busy 導致從未進入 SQL callback，domain `FnOnce` 執行 **0 次**；重試後首次進入 callback 則執行 **1 次**。進入後若遇 Busy 重試，重讀並比較 `base digest`，僅重放 `staged DB mutation`，**絕不重跑 domain `FnOnce`**。
  5. **Marker 區分與同交易提交**：嚴格區分 `schema format marker`（資料庫與結構版本）與 `mutation marker`（單筆寫入交易唯一識別）。唯一 `mutation marker` 與確定寫入的 **`staged digest`** 置於同一交易提交，不可僅以 `base digest` 作為 commit 證據；domain `Err` 原樣回傳且零寫入（0 rows / 0 key）。
  6. **`OutcomeUnknown` 與 `PostCommit` 分類**：`OutcomeUnknown` 須於鎖內透過 `mutation marker` 與 `staged digest` 重查對帳；`PostCommit` 代表資料確定已提交、僅後步驟失敗，不可降級為 `OutcomeUnknown`。兩者均禁止盲目重試。
- **階段 B 唯讀互斥路徑（`with_lock_and_deadline` → `inspect`）**：
  - 階段 B 僅做唯讀互斥，於 `inspect` 讀取並驗證快照一致性、全任務集、`tab_receipt_digest` 與完整 `CloseEligibilityToken` 後，**僅執行 terminal gate 一次**，其後不可再有任何可能失敗的儲存操作。

### 2.3 最小可重用 Backend 合約與 TDD 驗證矩陣
- **最小 backend 合約**：`init_new` / `open_existing`（獨立資源）、`with_lock_and_deadline`（跨 handle／跨程序互斥）、唯讀 `inspect`、`run_tx_reconcile`（以 `mutation marker`＋`staged digest` 對帳）。
- **隔離實證順序**：先完成 `#503` 獨立 domain fixture 契約測試，再對固定 `#502` 來源的真 RSQLite 驗證：
  1. Busy 發生於進入 callback 前（0 次）與進入 staging 後（1 次）的 `FnOnce` 執行次數。
  2. Domain `Err`：0 rows / 0 idempotency key，commit 前失敗完整回滾。
  3. `mutation marker`＋`staged digest` 對帳：明確區分 `OutcomeUnknown`（鎖內重查對帳）與 `PostCommit`（已提交但後步驟失敗），皆不盲目重試。
  4. 雙 handle／雙程序競爭：`close` 本身取鎖／讀驗／判斷失敗時不關閉；新 `assign` 先成功時讓舊選取失效；若 `close` 先入臨界區，並行 `assign` 不可插入且須於取鎖後重新驗證即時狀態。
  5. 既有不變量：`profile_id` ID 唯一、伺服器身分、stale `input_seq` 與歷史 `Accepted` 任務不可被跳過。

### 2.4 第一批邊界（現狀）
- `src/task_receipts/store.rs` 定義儲存抽象介面 `ReceiptStore` 與隔離測試用 `MemoryStore`；RSQLite adapter 待下一批依本契約實作。

---

## 3. 多 Agent 共用模型與防偽造／防過時規則

- **支援種類**：`Claude`、`Codex`、`Agy` 共用完全相同的資料結構與狀態機。
- **伺服器推導身分**：`profile_id`、`workspace_key`、`tab_id`、`reviewer_tab_id`、工作根目錄 `work_root`、即時分頁實例與 `input_seq` 一律由控制層與終端擁有端推導，**不信任客戶端自填 ID、實例綁定或目錄**（偽造 `claimed_caller_tab_id`、偷帶欄位或越界工作目錄直接拒絕）。
- **指派與重試規則**：`assign_task` 的目標工作者實例綁定與工作根目錄皆取自可信 `WorkerTargetContext`（絕不取自主控呼叫端或客戶端請求）；所有重送請求（idempotency retry）在回傳快取結果前，必須先重新核對活的 `work_root` 與即時身分綁定，失效者直接拒絕而非回傳舊結果。
- **未知 ID 絕不相等**：`strict_ids_equal(None, None)` 與空字串一律回傳 `false`，保守保留。
- **明確存活實例與續接界線**：
  - 綁定欄位：`(profile_id, workspace_key, tab_id, console_tab_id, server_work_root, tab_reopen_epoch, task_generation, shell_pid, shell_started_us, agent_pid, agent_started_us, agent_kind, conversation_id, input_seq)`。
  - **存活實例 ≠ 可續接**：明確標示各 agent 續接證據等級（`Claude` 附清理期限提醒、`Agy` 本機追蹤、`Codex` 目前不支援自動續接）。
- **完整勾選憑證（`CloseEligibilityToken`）**：
  - 清單勾選、評估判定與最後終端檢查共同綁定同一組：工作區、Profile、分頁實例、主控、伺服器工作根目錄、任務世代、最新實際交件與 `Accept` 決定（及版本雜湊）與 `input_seq`。
  - 中途出現新指派、或切換到另一個已核准任務，**即使完全沒有新鍵入也須立即取消舊勾選**。
- **多任務獨立交件與嚴格狀態機**：
  - 同一分頁可有多筆獨立任務，**各自可交件、阻塞與經主控審核**。
  - 嚴格允許轉換：`Assigned -> Submitted | Blocked`、`Blocked -> Submitted | Blocked`、`Submitted -> Accepted | Returned`、`Returned -> Submitted`；`Accepted` 與 `Invalidated` 為終態，禁止重新交件或重複審查；退回的舊 `delivery_id` 永久作廢不得重用。
  - **關閉條件**：同一分頁上的**每一項任務**都必須通過 `Accepted` 與完整證據驗證；任何一項仍未驗收即阻擋關閉。

---

## 4. 驗證與保留原因規則（未知一律保留）

### 4.1 程式碼變更（`CodeChange`）
- 必須從伺服器已知的可信 `work_root` 進行驗證；不符或越界一律保留（`UntrustedWorkRoot`）。
- 須非預設分支（`main`、`master` 或 `origin/HEAD` 目標）且非 detached `HEAD`。
- Git 狀態檢查使用 `--untracked-files=all -z`（涵蓋未追蹤資料夾內深層檔案）；**任何查詢錯誤或逾時皆視為未知保留（`WorktreeCheckFailed`），絕不視為乾淨**。
- 本地 `HEAD` 須精確等於提交的 commit SHA。
- 須經外部 PR/MR 驗證（`gh` / `glab` 或測試替身），且**具備實際子程序逾時中止**：
  - 核對精確遠端 repo（GitHub `owner/repo`、GitLab project path/id）、精確來源分支、並排除 fork 來源（`head.repo.full_name != owner/repo` 或 `source_project_id != target_project_id`）。
  - 必須**完整分頁查詢**（遇分頁上限截斷即 fail-closed 保留），任一頁有進行中／草稿／待審 PR 即阻擋。
  - 已合併 PR 須包含提交的 commit（`head_oid` 在本地物件庫時以 `git merge-base --is-ancestor <submitted_sha> <head_oid>` 驗證，涵蓋 squash / merge / rebase；不在本地時僅接受精確相等）。

### 4.2 非程式碼交件（`NonCode`）
- 必須指向伺服器可信 `work_root` 內已保存於磁碟的成品檔案（防路徑穿越與 symlink 逃逸），可獨立重算並核對 SHA-256。
- 若位於 Git worktree 內，同樣以 `--untracked-files=all` 驗證工作區乾淨；**Git 檢查出錯絕不視為乾淨**。
- 缺檔、不可讀、雜湊不符或工作區不乾淨一律保留。

### 4.3 硬性與即時保留條件
- 主控分頁、已釘選分頁、一般終端、暫時 `tty` 分頁、`#217` 未啟動／啟動中／恢復中分頁。
- 缺少交件、非最新指派、待審、已退件、阻塞回報、同分頁另有未核准任務、對話已更換、分頁已重開、主控變更、工作根目錄不符、未知 ID／狀態、`daemon` 失聯。
- 即時狀態非 `Idle`/`Done`（`Working`/`Blocked`/`Error`/`Unknown`）、尚有子任務或暫停工作、有待回答問題、有排程／Loop、有背景或脫離程序、有待送出文字。
- 輸入框有任何未送出草稿、暫存草稿、shell mode、開啟選單或無法讀取（**絕不顯示輸入或題目內容**）。

---

## 5. 兩階段邊界與 20 筆可復原上限保護

- **階段 A（非原子外部預檢）**：檢查儲存快照一致性、任務與決定紀錄、本地 Git / 成品 SHA-256、PR/MR 合併狀態；外部工具與網路非原子，不作過度保證。
- **階段 B（終端擁有端與儲存異動共用序列化臨界區）**：`execute_close_plan` 透過 `ReceiptStore::with_serialized_read` 在同一個與所有任務寫入交易互斥的臨界區內，重新核對全任務集、`tab_receipt_digest`、完整 `CloseEligibilityToken`、即時狀態、待答／Loop／背景／草稿與 **20 筆可復原上限**，通過後直接完成軟關閉，杜絕「驗證通過後、實際關閉前」被並行新指派插入。
- **20 筆上限硬保護**：只計算目前佔用且**仍持有存活終端**的項目；若本次軟關閉會擠掉尚存活的可復原終端，立即拒絕並跳過（`UndoPoolLiveFull`），絕不硬關或擠出活終端。
- **誤觸與換頁防呆**：預設零勾選；取消或零勾選不做任何關閉；切到分頁查看後返回會保留完整憑證仍相符的勾選，並立即重算資格（失效或被新任務取代者自動取消並移入保留區）。

---

## 6. 使用者介面契約（與 `#501` 獨立）

- 入口：頂列 `可關閉 N` 按鈕開啟獨立對話框（不佔用右側 `#501` Inspector）。
- 標題／副標題：`可關閉的工作分頁` ／ `選擇要關閉的分頁。若有新工作或輸入，我們會保留它。`
- 按鈕：`取消`、`關閉所選分頁 (N)`、`全選`、`清除選擇`。
- 每列只呈現：分頁名稱、agent、短任務、已合併或已驗收狀態、`切到分頁`／`查看證據`；保留原因收合於 `查看保留中的分頁 (M)`，以白話呈現且不可勾選。
- 畫面不出現實作細節字眼（階段 A/B、原子、`input_seq`、實例、軟關閉池、ID、呼叫端、`#501`/`#502`、資料表、WAL 等）。
- 明確標示復原時間與限制：`關閉後 60 秒內可用 ⌘⇧T 復原，最多保留 20 個最近關閉的分頁；不會刪除資料夾、分支或檔案。`
- 對話框依內容伸縮並同時支援正常視窗（`1440×960`）與緊湊視窗（`900×600`）。

---

## 7. 第一批獨立模組與驗證範圍

- `src/task_receipts/mod.rs`：模組匯出。
- `src/task_receipts/model.rs`：多 agent 共用資料型別、`CloseEligibilityToken`、嚴格身分比對、欄位驗證與白話保留原因。
- `src/task_receipts/store.rs`：`ReceiptStore` 抽象介面與 `MemoryStore`（profile 分區、重複 ID 拒絕、交易式回滾、一致快照驗證、不可用／損壞模擬）。
- `src/task_receipts/git_verify.rs`：可信目錄隔離 Git 驗證（含 `--untracked-files=all` 與錯誤不視為乾淨）、非程式碼成品 SHA-256 驗證、`PrVerifier`／`CliPrVerifier`（精確 repo/branch/非 fork、完整分頁、實際逾時）。
- `src/task_receipts/service.rs`：`TaskReceiptService`（先認呼叫者再查重、伺服器 `work_root` 檢查、同分頁多任務各自交件、嚴格狀態機、原子交易）。
- `src/task_receipts/evaluator.rs`：整批一致性檢查、全任務核對、`SelectionState`（完整憑證綁定＋預設零勾選＋換頁重算）、`TerminalOwnerGate`／`FakeTerminalOwner`（階段 B 完整核對與 20 筆活終端上限硬保護）。
- `src/task_receipts/commands.rs`：供 CLI 與 MCP 共用的任務指令請求解析、執行與純文字顯示層（支援指派、回報、驗收、退回、列出結果；嚴格 `deny_unknown_fields` 並禁止任何代人關閉分頁的指令）。
- `tests/task_receipts.rs`：隔離測試套件（含 `tests/support/home.rs`，隔離 Git 與假 `gh`/`glab`，絕不關閉真實分頁）。
- 本批**不**改動 `Cargo.toml`、`Cargo.lock`、`src/lib.rs`、正式 CLI/MCP 入口或 Inspector。
