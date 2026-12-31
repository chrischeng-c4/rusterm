# Profile settings 設計稿說明（#518 · 第 4 版）

檔案：[profile-518.html](./profile-518.html)  
對象：Rusterm 0.10.0（對話框寬 `528 px`，高度 `420 / 570 / 720 px`）  
狀態：**第 4 版，尚未放上 Folio，等待擁有者核准**（version 4, not yet in Folio, waits for approval）。第 3 版沒有核准。Folio 上仍是第 1 版。核准前不寫測試與程式碼。

產品畫面全部是英文，和現在的 app 一樣。畫面外的說明是中文；「中文對照」按鈕列出英文的意思。

## 兩件分開的事

| 階段 | 帳號 | 內容 |
| --- | --- | --- |
| **第一步** | 每個代理**現在在這台 Mac 上用的帳號** | 檢查三個代理並可登入；加上 ROLES（[#518](https://github.com/chrischeng-c4/rusterm/issues/518)） |
| 之後 | **每個 Profile 自己的帳號** | agy（[#427](https://github.com/chrischeng-c4/rusterm/issues/427)）、Codex（[#536](https://github.com/chrischeng-c4/rusterm/issues/536)）；自動信任另見 [#493](https://github.com/chrischeng-c4/rusterm/issues/493) |

第一步的自訂 Profile 只有 Claude Code 有自己的帳號。agy 與 Codex 是整台 Mac 共用的，畫面寫明「The account of this Mac, shared by all profiles」。

## 第 4 版改了什麼

1. 第一步就有三個代理的登入狀態、Sign in 與 Check login。
2. 新增狀態：檢查中、狀態不明、登入用的終端。
3. 代理未登入時，職位那列有 Sign in；找不到程式或狀態不明時有 Check login。
4. 有兩個以上 Profile 時，`Default` 保留 Copy workspaces…，和現在一樣；位置移到名稱那一列，省一列高度。
5. 第一步的列距縮小，Auto-Ask Nudge 改成一行，讓更多職位不用捲動就看得到。

## 登入與登出的規則

- **第一步的 agy／Codex 沒有 Sign out。** 登出會影響整台 Mac 和所有 Profile。需要時可在終端執行 `agy logout` 或 `codex logout`。Claude Code 的 Sign out 維持現在的樣子。
- **agy／Codex 已登入時，Sign in 不能按。** 再登入一次可能換掉整台 Mac 的帳號（這是假設，沒有實測）。未登入時那列寫明「Signs in for all profiles」。
- 狀態不明時 Sign in 可按，但不是主按鈕，因為多半其實已登入。
- 登入沿用現在 Claude Code 的做法：在視窗內開終端執行 `claude auth login`、`agy login` 或 `codex login`，結束後自動再檢查。Rusterm 不讀取密碼或代碼。
- 打開設定時自動檢查三個代理，不擋住畫面。現在的 app 要按 Check login 才檢查。
- 自訂 Profile 的新分頁使用 API key 時，Claude Code 的職位看 API key，不要求 OAuth 登入。

## 實際能查到什麼

2026-12-31 在一台 Mac 上實測。只執行唯讀檢查，沒有登入、登出，也沒有讀取憑證檔。「未登入」用空的設定資料夾測，「斷網」用無法連線的代理伺服器測。

| | Claude Code 2.1.358 | agy 1.6.7 | Codex 0.180.0 |
| --- | --- | --- | --- |
| 指令 | `claude auth status --json` | `agy login --status` | `codex login status` |
| 已登入 | 結束碼 0，`loggedIn: true` | 結束碼 0，`Signed in as …` | 結束碼 0，`Logged in using …`（在 stderr） |
| 未登入 | 結束碼 1，`loggedIn: false` | 結束碼 1，`not signed in` | 結束碼 1，`Not logged in`（在 stderr） |
| 斷網但已登入 | 仍是已登入 | **結束碼 1**，`could not verify saved credentials` | 仍是已登入 |
| 時間 | 約 0.1 秒 | 約 0.3 秒 | 不到 0.1 秒 |

因此：

- `agy login --status` 是 agy 說明中寫明的檢查（0 是已登入，其他是 1），比 `agy models` 合適。Hive 已經在用它（`src/hive/provider.rs`）。
- **agy 不能只看結束碼。** 斷網時也是 1。只有輸出 `not signed in` 才算未登入；其他失敗、逾時或看不懂的輸出都是「Not known」。
- Claude Code 與 Codex 斷網時仍回報已登入，所以它們的「Signed in」只表示這台 Mac 存有登入，不保證伺服器仍接受。
- agy 的輸出含有電子郵件。Rusterm 只取狀態，不顯示、不記錄輸出。Codex 用 API key 登入時的輸出沒有實測，同樣不記錄。
- 現在的程式把 Claude Code 檢查的任何失敗都當成「Not signed in」（`src/profile_view.rs` 的 `receive`）。第一步要把逾時等情況改成「Not known」。
- 檢查必須使用和新分頁相同的 `PATH`、`HOME` 與 `CODEX_HOME`，否則可能查到另一個帳號。

沒有實測：登入過期或被撤銷、Codex 用 API key 登入、把登入存在 Keychain 的 Codex、`agy login` 與 `codex login` 的實際流程。

## 不捲動看得到什麼（用 Chrome 量測）

| 畫面 | `420 px` | `570 px` | `720 px` |
| --- | --- | --- | --- |
| 第一步，自訂 Profile | 三個登入；Auto-Ask 與職位要捲動 | 三個登入、Auto-Ask、Console、Planner；**Worker 與 Reviewer 要捲動** | 全部 |
| 第一步，`Default` | 三個登入、Auto-Ask、Console | 全部 | 全部 |
| 全部完成，自訂 Profile | Auto-Ask、Console | 全部 | 全部 |
| 全部完成，`Default` | Auto-Ask、Console、Planner | 全部 | 全部 |

職位有提醒時會多一行，下面的職位會往下移。第一步的自訂 Profile 三個都未登入時，`570 px` 只完整看得到 Console。`570 px` 的每個設定畫面都不用捲動就看得到 Auto-Ask。

## 狀態

- 整體：`first-step`、`default`（全部完成）、`kbd-order`
- 職位（兩個階段）：`dropdown-open`、`custom-unverified`、`unsupported-combo`、`stale-offline`
- 登入（兩個階段）：`checking`、`role-signed-out`、`signed-out`、`missing-cli`、`not-known`、`signin-tab`、`signout-confirm`
- 各 Profile 自己的帳號（之後）：`auth-expanded`、`cannot-separate`
- 自動信任（之後）：`trust-on-empty`、`trust-on-projects`、`trust-refused`、`trust-revoke-confirm`

網址參數：`?state=<名稱>&phase=first|full&height=420|570|720&profile=custom|default|only&capture=1`。`only` 是只有一個 Profile 的 `Default`。

## 與現在的 app 不同的地方

1. 底部的訊息和 Close 併成一行。
2. Auto-Ask Nudge 從兩層改成一行，分段按鈕高 `30 px`。
3. New tabs 與 New tab with… 併成一列；「Both methods share Claude history.」與企業登入的說明不再顯示。
4. `Default` 的 Copy workspaces… 移到名稱那一列。

## 需要擁有者決定的事

1. **對話框最大高度維持 `530 px`，還是放寬到 `570 px`？** 尚未決定。**建議** `570 px`；`530 px` 時，第一步的自訂 Profile 只完整看得到 Console，`Default` 的 Reviewer 要捲動。Auto-Ask 仍看得到。
2. **agy／Codex 在第一步不提供 Sign out，已登入時 Sign in 不能按，可以嗎？** **建議**可以。
3. **收回自動信任後，直接從清單移除，還是留一行紀錄？** **建議**直接移除。
4. **Planner 要不要也標「can still write files」？** **建議**不標；實際權限由 [#515](https://github.com/chrischeng-c4/rusterm/issues/515) 決定。
