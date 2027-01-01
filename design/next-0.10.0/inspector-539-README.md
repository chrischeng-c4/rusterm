# Tab Inspector 的訊息（#539 · 第 2 版）

檔案：[inspector-539.html](./inspector-539.html)，圖片在 [pictures](./pictures/)（`539-*.png`）  
對象：Rusterm 0.10.0，Tab Inspector 寬 `320 px`  
狀態：**第 2 版，擁有者已於 2027-01-01 核准**（version 2, approved by the owner）。核准的檔案是 commit `c99305f` 的 `inspector-539.html`，SHA-256 `bb4a55351ba6db57c1eb9ebc7219659b7b2a9d2e566a9f766a2d3635ae6f6bda`。  
Folio：程式庫 **Rusterm Design 2027**，asset `design-rusterm-inspector-539`，**v1 = 設計第 2 版（已核准）**。2027-01-01 放入，SHA-256 與上面核准的檔案相同。這是新的程式庫，版本從 1 開始；舊的 **Rusterm Design** 沒有還原，裡面的第 1 版不在這裡。檔案從 `../../assets/fonts` 載入三個字型，Folio 的檢視器改用系統字型顯示；準確的外觀以 `pictures/` 的圖片為準。

核准後沒有再改 `inspector-539.html`，所以頁面上方仍寫著「待核准」。以這份說明為準。

## 擁有者的決定（2027-01-01）

1. Inspector 改成可收合、可改順序的區塊（`frame=sections`）。頁籤版只是對照，不做。
2. 已送達、已取走、已撤回和失敗的訊息紀錄，重開 Rusterm 後清空，和現在一樣。等待中的訊息照舊保留。

產品畫面全部是英文，和現在的 app 一樣；畫面外的說明是中文。

## 訊息的內容（兩種版面都一樣）

- **等待中：**順序、寄件分頁、等了多久、為什麼還在等。長訊息先顯示 3 行。
- **Received／Sent：**對方、時間、內容、結果（`Delivered`、`Taken by the agent`、`Withdrawn by the sender`、`Not delivered: <原因>`）。
- 打開這裡不會標成已讀，也不改順序。文字只當文字顯示。
- 沒有訊息時只有一行字。
- `Send now…`（狀態 `send-now`）是 #510 還沒做的部分，這裡只保留位置。

## 版面：區塊或頁籤

| | 區塊（`frame=sections`，建議） | 頁籤（`frame=pages`） |
| --- | --- | --- |
| 看法 | 一欄，可收合、可改順序；問題和訊息能同時看到 | 一次一頁，和現在一樣 |
| 寬度 | 沒有限制 | 四個頁籤最滿時用 `284 px`，可用 `288 px`，而且字和間距都要比現在小一點。加上 Loops（#400）就放不下 |
| 改動 | 較大：整個 Inspector 都換 | 較小：多一頁 |

區塊版的規則：

- 順序和展開的區塊是全部分頁共用的一個設定，重開後還在。
- 改順序：拖曳 `⋮⋮`，或焦點在標題時按 `⌥↑`、`⌥↓`。
- 只有「必須回答」的問題（[#537](./questions-537-README.md)）等待時會移到最上面並展開，答完後回到原本的順序。
- 收合的區塊不讀取任何東西；標題仍有數量。
- 很長的紀錄先顯示最新 5 則和 `Show all`，下面的區塊不會被推走。
- Shell 分頁沒有 `Processes`；有問題時才有 `Questions`。

## 狀態

`messages`、`sent`、`empty`、`send-now`、`open`、`folded`、`question`、`move`、`long`、`shell`

網址參數：`?state=<名稱>&frame=sections|pages&win=wide|narrow&capture=1`

## 現在的程式還缺什麼

- 訊息紀錄沒有時間（`MsgRecord`，`src/lib.rs`），要新增才能顯示。
- 紀錄只在記憶體裡，整個視窗最多 500 則，重開後已送出的就沒有了。畫面因此寫 `The list starts again when Rusterm restarts.`
- 「可以之後回答」的答案會以 `You` 的名義出現在等待中的訊息裡，現在沒有這種寄件者。

## 第 2 版改了什麼

畫面改成英文並照現在的 app 畫；拿掉中文介面和淺色主題；先做完「訊息」本身，再比較兩種版面；改順序從三個步驟減成一個按鍵。
