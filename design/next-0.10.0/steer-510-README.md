# 立刻把訊息交給代理（#510 第 3 部分）

檔案：[steer-510.html](./steer-510.html)，圖片在 [pictures](./pictures/)（`510-*.png`）  
對象：Rusterm 0.10.0  
狀態：**第 1 版，擁有者已於 2027-01-02 核准**（version 1, approved by the owner）。核准後只把頁面上方的「草稿」改成「已核准」；這個檔案在 commit `461ed86`，SHA-256 `c991a7fd114d977b393b3ac0871c33f723f9619a1243cedab2b124677d2096f0`。  
Folio：程式庫 **Rusterm Design 2027**，asset `design-rusterm-steer-510`，**v2 = 設計第 1 版（已核准）**，2027-01-02 放入，讀回後與上面的檔案相同。v1 是標成草稿的同一份設計，SHA-256 `852bb11bc05b26d56ad50ba951aa7b805f003cce6681c12cfdce277a575c1669`。檔案從 `../../assets/fonts` 載入三個字型，Folio 的檢視器改用系統字型顯示；準確的外觀以 `pictures/` 的圖片為準。

[#539 的設計](./inspector-539-README.md)已核准 `Send now…` 的位置和確認問句。這裡補上還沒畫的部分：送出中、已交出、失敗、不能按，以及 `agy`。產品畫面是英文，畫面外的說明是中文。

## 規則

1. 只有你能按。代理和其他分頁沒有這個功能，照舊排隊。
2. 先確認一次，焦點在 `Cancel`。`Esc` 取消，什麼都不送。
3. 一次只送一則，其他訊息的順序不變。
4. 絕不越過問題、權限或登入提示，也不動你的草稿。這時按鈕是灰的，原因寫在上面。
5. 只送一次。按下的同時這一輪剛好結束，也只會到一次。
6. 送出中不能取消，因為可能已經開始輸入。

| 結果 | 畫面 |
| --- | --- |
| 已交出 | `Handed over into the running turn.` 顯示 3 秒，訊息移到 `Received` |
| 還沒輸入就停下 | `Not handed over: the input box changed. It waits as before.` 留在原位，可以再按 |
| 輸入了，但看不到結果 | 移到 `Received`，寫 `Not certain: …`，不再送 |
| `agy` | 沒有按鈕，只有 `agy takes messages only after its turn. Delivered in order then.`（擁有者 2027-01-02 同意） |

## 擁有者的決定（2027-01-02）

1. 第二則可以比第一則先送。
2. 按下的同時這一輪剛好結束，照樣送出這一則，不再問一次。

## 還沒證明的

- 執行中收到訊息後，三個代理各會怎麼做，由量測 A 確認。`agy` 的那句話也要等結果；如果它其實可以插話，就和其他兩個一樣有按鈕。
- 畫面只說「交給代理」，不保證代理馬上處理。Claude Code 通常在兩次工具之間才讀到。

## 狀態

`card`、`confirm`、`sending`、`done`、`failed`、`unknown`、`draft`、`question`、`agy`、`waits`。網址參數：`?state=…&win=wide|narrow&capture=1`。
