# 分頁列不顯示前綴（#561 第 3 步）

檔案：[tab-strip-561.html](./tab-strip-561.html)，圖片在 [pictures](./pictures/)（`561-*.png`）  
對象：Rusterm 0.10.0  
狀態：**第 1 版，擁有者已於 2027-01-01 核准**（version 1, approved by the owner）。核准的檔案是 commit `b5e2ac3` 的 `tab-strip-561.html`，SHA-256 `b096377681e4f6bdaba9f01b51fba48cfa1fee961d4cd7ca6eec17d75ed4ede0`。  
Folio：程式庫 **Rusterm Design 2027**，asset `design-rusterm-tab-strip-561`，**v1 = 設計第 1 版（已核准）**。2027-01-01 放入，SHA-256 與上面核准的檔案相同。這是新的程式庫，版本從 1 開始。檔案從 `../../assets/fonts` 載入三個字型，Folio 的檢視器改用系統字型顯示；準確的外觀以 `pictures/` 的圖片為準。

核准後沒有再改 `tab-strip-561.html`，所以頁面上方仍寫著「草稿 · 待核准 · 不在 Folio」。以這份說明為準。

規則已在 [#561](https://github.com/chrischeng-c4/rusterm/issues/561) 核准，這裡只決定畫面。產品畫面是英文，畫面外的說明是中文。

## 哪裡顯示哪一種名稱

| 只顯示後半段（`login`） | 顯示完整名稱（`checkout:login`） |
| --- | --- |
| 分頁列、釘選的分頁 | Go to tab（⌘P）、Inspector 標題、Tab settings |
| 工作區的分頁清單 | 通知、訊息、問題、指令的結果 |
| 分頁列的改名欄位 | 螢幕報讀，在分頁列和清單也一樣 |

截斷的長度不變：22 欄，釘選 14 欄。沒有名稱的分頁照舊顯示資料夾（0.11.0 才處理）。

## 改名

- 欄位只有後半段，所以刪不掉前綴。貼上自己的前綴會自動去掉。Tab settings 有空間，前綴以灰字放在欄位前面。
- 不能用的名稱：按 `Enter` 後欄位留著，下面說明原因。`Esc` 或點別處就保留舊名。

| 情況 | 文字 |
| --- | --- |
| 已被使用 | `Another tab of checkout is called “reviewer”.` |
| 寫了別的工作區 | `“docs” is another workspace. Leave out “docs:”.` |
| 工作區名稱已被使用 | `A workspace in the profile “Work” is called “docs”.`；同一個 Profile 時是 `Another workspace is called “docs”.` |
| 工作區名稱有冒號 | `A workspace name cannot have a colon.` |

- 工作區改名時，先說明會一起改的分頁：`Its 5 named tabs change too, for example “checkout:login” to “shop:login”.`

## 第一次開新版

- 終端機上方有一行提示和 `Show changes`，每個分頁都看得到，不搶焦點，也不擋住工作。沒有改任何名稱時不出現。
- 清單先列加了編號、去掉冒號和舊前綴的，再列只加前綴的。`Later` 保留提示，`Done` 才結束；重開 Rusterm 後，還沒按 `Done` 的提示仍在。

## 擁有者的決定（2027-01-01）

三項都照建議核准：

1. **Go to tab 拿掉重複的工作區名稱**。前綴已經寫了工作區，只有沒名稱的分頁還需要。
2. **提示沒有 ✕，要按過 `Done` 才消失**。清單只有一份，直接關掉就看不到改了哪些名稱。
3. **撞名時只說明，不提供「改用 `reviewer-2`」的按鈕**。你自己取的名稱由你決定，畫面也比較簡單。

### 補充（2027-01-02）

三項都照建議核准。頁面和圖片沒有畫出這些，以這裡的文字為準：

1. **工作區名稱超過 64 位元組**：顯示 `This workspace name is too long.`，位置和外觀同其他不能用的工作區名稱。
2. **改名清單多兩種原因**：前綴是別的工作區時，寫 `“docs” is another workspace.`；分頁的工作區自己改了名稱時，寫 `The workspace is now called “api-2”.`
3. **Inspector 的 Start Claude**：自己輸入的名稱已被使用時就拒絕，按鈕不能按，並顯示和改名欄位相同的說明。欄位仍是完整名稱。

## 狀態

`compare`、`strip`、`edit`、`taken`、`other`、`settings`、`settings-taken`、`list`、`goto`、`workspace`、`workspace-taken`、`notice`、`names`

網址參數：`?state=<名稱>&win=wide|narrow&capture=1`。在頁面上可以按兩下名稱試著改名。

這一步要和 #561 第 2 步（加前綴）在同一版發行。圖裡的圖示只是示意，實際沿用 app 現有的圖示。
