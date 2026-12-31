# Profile settings 設計稿說明（#518 · 第 3 版）

檔案：[profile-518.html](./profile-518.html)  
對象：Rusterm 0.10.0（對話框寬 `528 px`，高度 `420 / 570 / 720 px`）  
狀態：**第 3 版，尚未放上 Folio，等待擁有者核准**（version 3, not yet in Folio, waits for approval）。Folio 上仍是第 1 版。核准前不寫測試與程式碼。

產品畫面全部是英文，和現在的 app 一樣。只有畫面外的說明是中文；「中文對照」按鈕列出英文的意思。

## 先做哪一部分

| 階段 | 內容 | Issue |
| --- | --- | --- |
| **第一步（第一個 PR）** (`first-step`) | 只加 ROLES。Claude Code 登入與 Auto-Ask Nudge 維持現在的樣子 | [#518](https://github.com/chrischeng-c4/rusterm/issues/518) |
| 之後 | agy 與 Codex 登入，三個代理收成一行 | [#427](https://github.com/chrischeng-c4/rusterm/issues/427)、[#536](https://github.com/chrischeng-c4/rusterm/issues/536) |
| 之後 | Auto-trust folders；Auto-Ask Nudge 改成一行，放在它下面 | [#493](https://github.com/chrischeng-c4/rusterm/issues/493) |

打開檔案時先顯示第一步。上方的「階段」可切換，職位的各種狀態在兩個階段都能看。

第一步只知道 Claude Code 有沒有登入，所以用 agy 或 Codex 的職位不會提醒「未登入」。

## 第 3 版改了什麼

1. 產品畫面改為英文，沿用 `src/profile_view.rs` 的文字。
2. Auto-Ask Nudge 移到職位上方，有 Inherit、On、Off。`570 px` 的每個設定畫面都不用捲動就看得到。
3. 職位名稱是 Console、Planner、Worker、Reviewer，與 `--role` 相同。
4. 外觀回到現在的樣子：等寬字大寫標題、狀態點、圓鈕、沒有卡片。確認登出沿用現在的確認頁。
5. `Default` 不顯示 Rename、Copy workspaces…、Remove profile。
6. 補回第 2 版漏掉的現有功能：API key 的兩個按鈕與 New tab with…。
7. 「Refresh list」移到模型選單底部，讓職位區少一列。

第 2 版的決定不變：四個職位、Console 預設 `low`、Worker 交出 PR／MR 而不寫 issue。

## 不捲動看得到什麼（用 Chrome 量測）

| 畫面 | `420 px` | `570 px` | `720 px` |
| --- | --- | --- | --- |
| 第一步，自訂 Profile | 登入；Auto-Ask 要捲動 | Auto-Ask、Console 的欄位 | Auto-Ask、四個職位的欄位；Reviewer 的說明要捲動 |
| 第一步，`Default` | Auto-Ask、Console | Auto-Ask、四個職位 | 全部 |
| 全部完成，自訂 Profile | Auto-Ask、Console | Auto-Ask、四個職位 | 全部 |
| 全部完成，`Default` | Auto-Ask、Console、Planner | Auto-Ask、四個職位 | 全部 |

有登入問題或展開清單時，職位會往下移，但 `570 px` 仍看得到 Auto-Ask。Close 一直固定在底部。

## 狀態

- 整體：`first-step`、`default`（全部完成）、`kbd-order`
- 職位：`dropdown-open`、`custom-unverified`、`unsupported-combo`、`stale-offline`、`missing-cli`
- 登入（之後）：`auth-expanded`、`signed-out`、`role-signed-out`、`cannot-separate`、`signout-confirm`
- 自動信任（之後）：`trust-on-empty`、`trust-on-projects`、`trust-refused`、`trust-revoke-confirm`

網址參數：`?state=<名稱>&phase=first|full&height=420|570|720&profile=custom|default&capture=1`。

## 與現在的 app 不同的地方

1. 底部的訊息和 Close 併成一行，省下的高度給職位。平常顯示「Defaults for new tabs. Any agent can take any role.」，更改後顯示現有的「Applies to new tabs only.」。
2. 現在的程式在有兩個以上 Profile 時，`Default` 也會顯示 Copy workspaces…。這份設計畫的是沒有這個按鈕的樣子，沒有要求移除該功能。
3. 全部完成後，Auto-Ask Nudge 從現在的兩層（標題在上、按鈕在下）變成一行。

## 需要擁有者決定的事

1. **對話框最大高度維持 `530 px`，還是放寬到 `570 px`？** 尚未決定。
   - **建議** `570 px`：全部完成後，四個職位都放得下。`530 px` 時，自訂 Profile 的 Reviewer 會被切到（`Default` 放得下），Auto-Ask 仍看得到。第一步的自訂 Profile 在兩種高度都要捲動才看得到全部職位。
2. **收回自動信任後，直接從清單移除，還是留一行紀錄？**
   - **建議**直接移除。
3. **Planner 要不要也標「can still write files」？**
   - **建議**不標。Planner 要寫設計檔，可寫是正常的；實際權限由 [#515](https://github.com/chrischeng-c4/rusterm/issues/515) 決定。
