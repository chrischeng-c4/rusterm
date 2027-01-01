# Profile settings 設計稿說明（#518 · 第 4 版）

檔案：[profile-518.html](./profile-518.html)  
對象：Rusterm 0.10.0（對話框寬 `528 px`，高度 `420 / 570 / 720 px`）  
狀態：**第 4 版，擁有者已於 2026-12-31 核准**（version 4, approved by the owner）。核准的檔案是 commit `b465b64` 的 `profile-518.html`，SHA-256 `45e87613504da83fb91f3353cdec326f2a9b34f466210d9812673d88f591b317`。  
Folio：**第 4 版不在 Folio。** 2027-01-01 查過：這台 Mac 沒有 Folio 伺服器，也沒有 **Rusterm Design** 的資料；原本的資料在舊的 Mac，有沒有備份不明，等擁有者決定。在那之前以 Git 的檔案為準。之前放過第 1 版（`design-rusterm-profile-518`）。上面的 commit 和 SHA-256 就是要放上去的檔案。

核准後沒有再改 `profile-518.html`，所以頁面上方仍寫著「待核准」，頁面下方仍寫著高度尚未決定。以這份說明為準。

產品畫面全部是英文，和現在的 app 一樣。畫面外的說明是中文；「中文對照」按鈕列出英文的意思。

## 範圍

擁有者在 2026-12-31 決定：先做職位，各 Profile 分開的帳號排在 0.10.0 最後。這份設計只包含：

1. 四個職位：Console、Planner、Worker、Reviewer。
2. 三個代理的登入檢查與登入，用的是**每個代理現在在這台 Mac 上的帳號**。
3. Auto-Ask Nudge。

自訂 Profile 只有 Claude Code 有自己的帳號，和現在一樣。agy 與 Codex 是整台 Mac 共用的，畫面寫明「The account of this Mac, shared by all profiles」。

不在這份設計裡：

- 各 Profile 自己的 agy 與 Codex 帳號（[#427](https://github.com/chrischeng-c4/rusterm/issues/427)、[#536](https://github.com/chrischeng-c4/rusterm/issues/536)）。只留一個標明「之後」的示意狀態 `later-accounts`，不是定案，也不必現在核准。
- 自動信任（[#493](https://github.com/chrischeng-c4/rusterm/issues/493)）。它會有自己的設計。

## 第 4 版改了什麼

1. 有三個代理的登入狀態、Sign in 與 Check login。
2. 新增狀態：檢查中、狀態不明、登入用的終端。
3. 代理未登入時，職位那列有 Sign in；找不到程式或狀態不明時有 Check login。
4. 有兩個以上 Profile 時，`Default` 保留 Copy workspaces…，和現在一樣；位置移到名稱那一列，省一列高度。
5. 列距縮小，Auto-Ask Nudge 改成一行，讓更多職位不用捲動就看得到。

## 登入與登出的規則

- **agy／Codex 沒有 Sign out。** 登出會影響整台 Mac 和所有 Profile。需要時可在終端執行 `agy logout` 或 `codex logout`。Claude Code 的 Sign out 維持現在的樣子。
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
- 現在的程式把 Claude Code 檢查的任何失敗都當成「Not signed in」（`src/profile_view.rs` 的 `receive`）。這次要把逾時等情況改成「Not known」。
- 檢查必須使用和新分頁相同的 `PATH`、`HOME` 與 `CODEX_HOME`，否則可能查到另一個帳號。

沒有實測：登入過期或被撤銷、Codex 用 API key 登入、把登入存在 Keychain 的 Codex、`agy login` 與 `codex login` 的實際流程。

## 不捲動看得到什麼（用 Chrome 量測）

| 畫面 | `420 px` | `570 px` | `720 px` |
| --- | --- | --- | --- |
| 自訂 Profile | 三個登入；Auto-Ask 與職位要捲動 | 三個登入、Auto-Ask、Console、Planner；**Worker 與 Reviewer 要捲動** | 全部 |
| `Default` | 三個登入、Auto-Ask、Console | 全部 | 全部 |

職位有提醒時會多一行，下面的職位會往下移。自訂 Profile 三個都未登入時，`570 px` 只完整看得到 Console。`570 px` 的每個設定畫面都不用捲動就看得到 Auto-Ask。

## 狀態

- 整體：`first-step`（一般狀態，打開時顯示）、`kbd-order`
- 職位：`dropdown-open`、`custom-unverified`、`unsupported-combo`、`stale-offline`
- 登入：`checking`、`role-signed-out`、`signed-out`、`missing-cli`、`not-known`、`signin-tab`、`signout-confirm`
- 之後，不在 #518：`later-accounts`

網址參數：`?state=<名稱>&height=420|570|720&profile=custom|default|only&capture=1`。`only` 是只有一個 Profile 的 `Default`。

## 與現在的 app 不同的地方

1. 底部的訊息和 Close 併成一行。
2. Auto-Ask Nudge 從兩層改成一行，分段按鈕高 `30 px`。
3. New tabs 與 New tab with… 併成一列；「Both methods share Claude history.」與企業登入的說明不再顯示。
4. `Default` 的 Copy workspaces… 移到名稱那一列。

## 擁有者的決定（2026-12-31）

1. 對話框最大高度放寬到 `570 px`。
2. agy 與 Codex 不提供 Sign out，已登入時 Sign in 不能按。
3. Planner 那一列照設計稿，不標「can still write files」。Planner 會寫檔案；[#515](https://github.com/chrischeng-c4/rusterm/issues/515) 只管 Reviewer。
4. 登入檢查是 [#518](https://github.com/chrischeng-c4/rusterm/issues/518) 的第一個 PR，職位是第二個，不另開 issue。
5. 各 Profile 自己的帳號（#536、#427）排在 0.10.0 最後，#493 排在它們前面。
