# 共用資料夾信任：一個代理信任過，三個都信任（#493）

檔案：[trust-493.html](./trust-493.html)，圖片在 [pictures](./pictures/)（`493-*.png`）  
對象：Rusterm 0.10.0  
狀態：**第 4 版，擁有者已於 2027-01-02 核准**（version 4, approved by the owner）。核准的檔案 SHA-256 是 `d3efaa344aafd0d031495be760f5d4306a23e3254e3f40b53c8a565df47aa847`。和第 3 版只差 Claude Code 執行中的兩句話，原本 9 個畫面不變。  
Folio：程式庫 **Rusterm Design 2027**，asset `design-rusterm-trust-493`，**v4 = 設計第 4 版（已核准）**，2027-01-02 放入，讀回後與上面的檔案相同。v1 到 v3 是較早的版本。檔案從 `../../assets/fonts` 載入三個字型，Folio 的檢視器改用系統字型顯示；準確的外觀以 `pictures/` 的圖片為準。

擁有者在 2027-01-02 已同意：Rusterm 可以在 Claude Code 和 Codex 的設定各寫一筆主要資料夾；預設關閉、只限已信任過的專案、可以移除。這裡只決定畫面。產品畫面是英文，畫面外的說明是中文。

## 畫面

- **Profile settings 多一列 `Folder trust`**，在 Auto-Ask 下面：`Each asks`（預設）或 `Shared`。其他列都是已核准的 #518。
- **打開前先看一頁說明**：信任代表什麼、Rusterm 改了什麼、現在有哪些專案。焦點在 `Cancel`。
- **`Projects…` 是清單**：每個專案寫明你在哪個代理信任過，以及 Rusterm 加在哪裡。每一個都可以單獨停止共用。
- **關閉時**，Rusterm 加的項目一併拿掉，你自己給的信任不動。

## 規則

1. 專案是一個 Git 儲存庫，用它的主要資料夾辨認，包含所有 worktree。不是 Git 的資料夾照舊由代理自己問。
2. 從來沒信任過的專案，第一次仍由代理自己問。Rusterm 不代答，也不在提示裡輸入任何東西。
3. 某個代理有這個專案的紀錄，但沒有清楚寫著信任，就不共用，清單寫 `Not trusted in Codex.`（或 `Claude Code`、`agy`）。完全沒有紀錄的代理不算。只有你按 `Share` 才會改變。
4. 只有資料夾信任。執行指令、讀寫檔案、登入和 hook 的確認都不變。
5. Claude Code 和 Codex 各加一筆；`agy` 不留設定，每次啟動時才告訴它那一個資料夾。
6. 只拿掉 Rusterm 自己加的，而且內容沒有被改過的項目。Codex 的設定由所有 Profile 共用，所以別的 Profile 還在用時先留著。
7. 寫不進去時不重試，那個代理照舊自己問。
8. 資料夾換成另一個專案時，停止共用，要由你重新決定。
9. 從下一個啟動的分頁開始算，已開著的不受影響。

## Claude Code 執行中

只有真的還有項目沒寫進去或沒拿掉時，才換成這兩句；其他時候維持原本的句子。

| 時機 | 文字 | 位置 |
| --- | --- | --- |
| 打開共用 | `Claude Code is running and still asks. Rusterm tries again later.` | Profile settings 下方 |
| 關閉共用 | `Claude Code is running. Its entry is taken back later.` | Profile settings 下方 |
| 停止共用一個專案 | 同上一句 | 專案清單下方 |

## 擁有者的決定（2027-01-02）

1. 開關是 `Each asks`／`Shared`，打開前那一頁的按鈕是 `Share trust`。第 1 版的 `Trust once` 會被讀成「只信任這一次」，所以標題也改了，其他文字不變。
2. 關閉時，一併拿掉 Rusterm 加過的項目。
3. 你自己在 Rusterm 外面開的 worktree 也可以被信任，因為代理只認主要資料夾。

## 還沒證明的

- 三個代理怎麼記住「不信任」：**沒有量過**（2027-01-02 擁有者決定先不量）。所以規則 3 從嚴，畫面也不說「你按過不」。
- 執行中的 Claude Code 會不會蓋掉 Rusterm 加進它狀態檔的項目：沒登入時量不出來。所以只在沒有 Claude Code 可能使用這個設定資料夾時才寫，見 #493。
- 已量過：`agy` 的 `--settings` 會整份取代 `trustedWorkspaces`，所以每次啟動要傳「使用者原本的清單加上這一個資料夾」。

## 狀態

`off`、`turn-on`、`on`、`turn-off`、`projects`、`stop`、`not-shared`、`problem`、`empty`、`on-running`、`off-running`、`stop-running`。網址參數：`?state=…&height=420|570|720&profile=custom|default|only&capture=1`。專案名稱和路徑都是假的。
