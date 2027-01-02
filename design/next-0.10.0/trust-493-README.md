# 共用資料夾信任：一個代理信任過，三個都信任（#493）

檔案：[trust-493.html](./trust-493.html)，圖片在 [pictures](./pictures/)（`493-*.png`）  
對象：Rusterm 0.10.0  
狀態：**第 2 版，擁有者已於 2027-01-02 核准**（version 2, approved by the owner）。核准的檔案是 commit `461ed86` 的 `trust-493.html`，SHA-256 `da7e34cc384077d402c6b3c6a0fd548cfefd845d6aef36d98c01bb865c140b3b`。  
Folio：程式庫 **Rusterm Design 2027**，asset `design-rusterm-trust-493`，**v2 = 設計第 2 版（已核准）**，2027-01-02 放入，讀回後與上面的檔案相同。v1 是第 1 版草稿。檔案從 `../../assets/fonts` 載入三個字型，Folio 的檢視器改用系統字型顯示；準確的外觀以 `pictures/` 的圖片為準。

擁有者在 2027-01-02 已同意：Rusterm 可以在 Claude Code 和 Codex 的設定各寫一筆主要資料夾；預設關閉、只限已信任過的專案、可以移除。這裡只決定畫面。產品畫面是英文，畫面外的說明是中文。

## 畫面

- **Profile settings 多一列 `Folder trust`**，在 Auto-Ask 下面：`Each asks`（預設）或 `Shared`。其他列都是已核准的 #518。
- **打開前先看一頁說明**：信任代表什麼、Rusterm 改了什麼、現在有哪些專案。焦點在 `Cancel`。
- **`Projects…` 是清單**：每個專案寫明你在哪個代理信任過，以及 Rusterm 加在哪裡。每一個都可以單獨停止共用。
- **關閉時**，Rusterm 加的項目一併拿掉，你自己給的信任不動。

## 規則

1. 專案是一個 Git 儲存庫，用它的主要資料夾辨認，包含所有 worktree。不是 Git 的資料夾照舊由代理自己問。
2. 從來沒信任過的專案，第一次仍由代理自己問。Rusterm 不代答，也不在提示裡輸入任何東西。
3. 你在任何一個代理按過「不信任」，就不共用。只有你按 `Share` 才會改變。
4. 只有資料夾信任。執行指令、讀寫檔案、登入和 hook 的確認都不變。
5. Claude Code 和 Codex 各加一筆；`agy` 不留設定，每次啟動時才告訴它那一個資料夾。
6. 只拿掉 Rusterm 自己加的，而且內容沒有被改過的項目。Codex 的設定由所有 Profile 共用，所以別的 Profile 還在用時先留著。
7. 寫不進去時不重試，那個代理照舊自己問。
8. 資料夾換成另一個專案時，停止共用，要由你重新決定。
9. 從下一個啟動的分頁開始算，已開著的不受影響。

## 擁有者的決定（2027-01-02）

1. 開關是 `Each asks`／`Shared`，打開前那一頁的按鈕是 `Share trust`。第 1 版的 `Trust once` 會被讀成「只信任這一次」，所以標題也改了，其他文字不變。
2. 關閉時，一併拿掉 Rusterm 加過的項目。
3. 你自己在 Rusterm 外面開的 worktree 也可以被信任，因為代理只認主要資料夾。

## 還沒證明的

- 三個代理怎麼記住「不信任」，由量測 A 確認。如果某個代理看不出來，規則 3 對它做不到，會再回來問你。
- `agy` 的 `--settings` 會不會蓋掉你的其他設定，也由量測 A 確認。會的話，`agy` 就維持自己問。
- #493 的內文仍寫著「不改代理的全域設定」和「只限 Rusterm 開的 worktree」，和上面的決定不同。要改的文字另有草稿，同意後才改。

## 狀態

`off`、`turn-on`、`on`、`turn-off`、`projects`、`stop`、`not-shared`、`problem`、`empty`。網址參數：`?state=…&height=420|570|720&profile=custom|default|only&capture=1`。專案名稱和路徑都是假的。
