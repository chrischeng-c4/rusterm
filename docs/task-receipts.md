# 任務交件證據與可關閉工作分頁清單（#503）

> **狀態**：業主已核准互動稿 `28c3130e`（2026-12-29）；目前進行第一批獨立模組 TDD（不改動主入口與真實分頁）。  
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

- 業主決定與 `#502` 信箱**共用 RSQLite 底層儲存**，由 `#502` 負責底層儲存評估與實作細節；本文件不預先寫死未實測的日誌模式、PRAGMA 或鎖定參數。
- **第一批邊界**：`src/task_receipts/store.rs` 先定義儲存抽象介面 `ReceiptStore` 與隔離測試用 `MemoryStore`（支援重試去重、快照重啟復原、不可用與損壞模擬）；待 `#502` 定案後再實作 RSQLite adapter。
- `#503` 與 `#502` **嚴格分開資料表與生命週期**：信箱送達／已讀／清除均不影響任務交件與驗收。
- 儲存不可用或損壞時，一律保留現狀（fail-closed）並回報 **0 筆可關閉**，絕不重建空資料覆蓋。

---

## 3. 多 Agent 共用模型與防偽造／防過時規則

- **支援種類**：`Claude`、`Codex`、`Agy` 共用完全相同的資料結構與狀態機。
- **伺服器推導身分**：`profile_id`、`workspace_key`、`tab_id`、`reviewer_tab_id`、即時分頁實例與 `input_seq` 一律由控制層與終端擁有端推導，**不信任客戶端自填 ID**（若帶偽造 `claimed_caller_tab_id` 直接拒絕）。
- **未知 ID 絕不相等**：`strict_ids_equal(None, None)` 與空字串一律回傳 `false`，保守保留。
- **明確存活實例與續接界線**：
  - 綁定欄位：`(tab_id, tab_reopen_epoch, task_generation, shell_pid, shell_started_us, agent_pid, agent_started_us, agent_kind, conversation_id, input_seq)`。
  - **存活實例 ≠ 可續接**：明確標示各 agent 續接證據等級（`Claude` 附清理期限提醒、`Agy` 本機追蹤、`Codex` 目前不支援自動續接）。
- **狀態機**：
  - `Assigned` → `Submitted`（交件）或 `Blocked`（阻塞，與交件區隔、不可核准）。
  - `Submitted` → `Accepted`（指定主控核准精確版本）或 `Returned`（退回，舊 `delivery_id` 永久作廢不得重用）。
  - `Returned` / `Blocked` → 僅能以**新的 `delivery_id`** 重新交件並重新驗收。
  - `Accepted` → 若有新指派、主控更換、新 commit、新輸入、重開、換對話或出現新工作即失效（`Invalidated`）。
- **每次審查與可關閉判定必核對**：
  1. 仍為該分頁**最新指派**（`assignment_id` 與 `task_generation`）。
  2. 仍為該任務**最新交件**且非已退回／已阻塞紀錄。
  3. 決定者為該任務**指定主控**且與目前工作區主控一致。
  4. 核准版本精確等於交件版本。
- **重試去重**：以 `(profile_id, op_kind, idempotency_key)` 搭配 payload SHA-256 指紋；同鍵同內容回傳原結果不重複建列，同鍵異內容回報 `IdempotencyConflict`。

---

## 4. 驗證與保留原因規則（未知一律保留）

### 4.1 程式碼變更（`CodeChange`）
- 須非預設分支（`main`、`master` 或 `origin/HEAD` 目標）且非 detached `HEAD`。
- Git worktree 須乾淨（無已追蹤變更、無未追蹤檔案；查詢失敗或逾時視為未知保留）。
- 本地 `HEAD` 須精確等於提交的 commit SHA。
- 須經外部 PR/MR 驗證（`gh` / `glab` 或測試替身）：
  - 不得有進行中／草稿／待審 PR；查詢失敗、離線、未登入或工具缺失皆保留。
  - 已合併 PR 須包含提交的 commit（`head_oid` 在本地物件庫時以 `git merge-base --is-ancestor <submitted_sha> <head_oid>` 驗證，涵蓋 squash / merge / rebase；不在本地時僅接受精確相等）。

### 4.2 非程式碼交件（`NonCode`）
- 必須指向**已保存於磁碟、位於工作根目錄內（防 symlink 逃逸）、可獨立重算並核對 SHA-256 的成品檔案**。
- 缺檔、不可讀、雜湊不符或工作區（若為 git repo）不乾淨一律保留。

### 4.3 硬性與即時保留條件
- 主控分頁、已釘選分頁、一般終端、暫時 `tty` 分頁、`#217` 未啟動／啟動中／恢復中分頁。
- 缺少交件、非最新指派、待審、已退件、阻塞回報、同分頁另有未核准任務、對話已更換、分頁已重開、未知 ID／狀態、`daemon` 失聯。
- 即時狀態非 `Idle`/`Done`（`Working`/`Blocked`/`Error`/`Unknown`）、尚有子任務或暫停工作、有待回答問題、有排程／Loop、有背景或脫離程序、有待送出文字。
- 輸入框有任何未送出草稿、暫存草稿、shell mode、開啟選單或無法讀取（**絕不顯示輸入或題目內容**）。

---

## 5. 兩階段邊界與 20 筆可復原上限保護

- **階段 A（非原子外部預檢）**：檢查儲存紀錄、本地 Git / 成品 SHA-256、PR/MR 合併狀態；外部工具與網路非原子，不作過度保證。
- **階段 B（終端擁有端單一序列化關卡）**：在同一操作內重新核對存活實例、`tab_reopen_epoch`、`input_seq`（檢查期間有新輸入即拒絕）、即時狀態、待答／Loop／背景／草稿，以及 **20 筆可復原上限**。
- **20 筆上限硬保護**：只計算目前佔用且**仍持有存活終端**的項目；若本次軟關閉會擠掉尚存活的可復原終端，立即拒絕並跳過（`UndoPoolLiveFull`），絕不硬關或擠出活終端。
- **誤觸與換頁防呆**：預設零勾選；取消或零勾選不做任何關閉；切到分頁查看後返回會保留仍合格的勾選，並立即重算資格（失效者自動取消並移入保留區）。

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
- `src/task_receipts/model.rs`：多 agent 共用資料型別、嚴格身分比對、欄位驗證與白話保留原因。
- `src/task_receipts/store.rs`：`ReceiptStore` 抽象介面與 `MemoryStore`（含去重、快照重啟復原、不可用／損壞模擬）。
- `src/task_receipts/git_verify.rs`：隔離 Git 驗證、非程式碼成品 SHA-256 驗證與 `PrVerifier`／`CliPrVerifier`（`gh`/`glab` 替身）。
- `src/task_receipts/service.rs`：`TaskReceiptService`（指派、交件／阻塞、退回／核准、主控與身分強制檢查、重試去重）。
- `src/task_receipts/evaluator.rs`：可關閉資格評估、選擇狀態與兩階段關閉關卡（`TerminalOwnerGate`／`FakeTerminalOwner`）。
- `tests/task_receipts.rs`：隔離測試套件（含 `tests/support/home.rs`，隔離 Git 與假 `gh`/`glab`，絕不關閉真實分頁）。
- 本批**不**改動 `Cargo.toml`、`Cargo.lock`、`src/lib.rs`、CLI/MCP 或 Inspector。
