> 歷史紀錄（v1→v2 升級步驟為舊版紀錄；下方 Default 與 `CLAUDE_CONFIG_DIR` 及 `.stopping` 規則仍適用）。

# 升級到含 Profile 的版本

本文的「升級順序」和「降版」兩節，是改名前的版本（Hangar）升級到含 Profile 版本的步驟；從 Hangar 0.6.2 換到 Rusterm 請看 [rename.md](rename.md)。

這一版把 `hangard` 協定改為 2，`workspaces.json` 改為版本 2。

## 升級順序

1. 先裝含 [#89](https://github.com/chrischeng-c4/rusterm/issues/89) 修正的舊版，並讓它開著，直到 Claude 分頁的 `claude_session_id` 寫進 `workspaces.json`。沒有 ID 的分頁升級後只會開成一般 shell。
2. 在舊版存好工作，停止所有分頁（結束時選 **Stop All & Quit**，或執行 `hangar daemon stop`）。
3. 安裝新版。
4. 打開新版。

若先裝了新版，舊的 `hangard` 仍在執行，新版會顯示 **Daemon update required** 畫面：

- **Close window** 只關視窗，分頁繼續執行。
- **Stop all and update…** 會先確認，確認後停止舊的 `hangard` 與所有分頁，再重新開啟 Hangar。畫面只顯示查得到的數字。

## 降版

- 第一次啟動時，原檔保留為同目錄的 `workspaces.json.v1.bak`，之後寫入版本 2。舊備份不會被覆蓋：已有 `.v1.bak` 且內容不同時（例如降版後又升級），新備份叫 `.v1.bak.2`、`.v1.bak.3`，降版時用編號最大的那一份。0.6.0 讀不了版本 2，會開啟預設視窗，不覆蓋檔案。
- 要降版：結束新版與它的 `hangard`，另存版本 2 的檔案，再把 `.v1.bak` 改回 `workspaces.json`。`.v1.bak` 是升級當下的狀態，之後的變更與新增的 Profile 不在裡面。
- Default 的 `~/.claude` 沒有被搬動或改寫。

## Default 與 `CLAUDE_CONFIG_DIR`

Default 一律使用 `~/.claude`。Rusterm 開的每個分頁都先移除啟動 Rusterm 時繼承到的 `CLAUDE_CONFIG_DIR`，避免從某個 Profile 的分頁啟動 Rusterm 時，Default 用到那個 Profile 的帳號。要讓 Default 用別的資料夾，在 shell 的啟動檔設定它。

## `rustermd` 的停止與沒有回應

- **Stop all and update…** 最多等 30 秒，期間顯示進行中。逾時可以再按一次；daemon 已經停了就直接繼續。
- 停止整個 `rustermd`（Stop all、`rusterm daemon stop`、SIGTERM）時，每個分頁先收到 SIGHUP，程式有最多 10 秒結束（例如 Claude 存檔約需 2 秒），之後才送 SIGKILL。所有分頁共用這段時間；全部結束就立刻繼續。`rustermd` 在分頁都結束後才移除 socket 並結束（#164）。0.6.2 與更早的版本不會等。
- 只關閉單一分頁時，寬限仍是 500 ms。
- 整個停止最多 20 秒。超過時（例如某個程式卡在不可中斷的等待而無法回收）`rustermd` 寫一行 log、移除 socket 並結束。由視窗啟動的 `rustermd` 沒有保存 log。
- 停止進行中就重新打開 Rusterm 時（#175），視窗顯示 **Your tabs are still ending**，不開分頁、不啟動第二個 `rustermd`，結束後自動重新開啟；同時等著的視窗只有一個會開。一秒內就結束的停止不顯示這個畫面。
- 30 秒後的畫面（**Check again** 與重開 Mac 的提示）只針對還沒結束的 `rustermd`。`rustermd` 已經結束、停止也過了 30 秒，就算分頁的程式或 `claude` 還活著，視窗照常打開；那一個對話由續接前的檢查擋住。
- 停止中的 `rustermd` 不再接受連線，外面看起來和當掉一樣。所以送出停止的一方（視窗、`rusterm daemon stop`）在送出前於 socket 旁寫 `<socket>.stopping`：`daemon` 一行（`rustermd` 本身），各分頁的程式和分頁底下的 `claude` 各一行（行程 ID 與啟動時間）；被拒絕就刪掉。背景的 `claude`（`claude daemon`、`bg-pty-host`、`bg-spare`、背景工作）本來就不隨分頁結束，不記。記下的 `rustermd` 還活著、送出超過 2 秒、而且照常回應招呼時，視窗照常連上它。
- 視窗的停止：`rustermd` 連停止前的 `status` 查詢都沒回應（10 秒）時，不送出停止，避免它日後恢復時突然停掉分頁。`rusterm daemon stop` 是明確的停止指令，照樣送出（這時不寫紀錄）。
- **全部停止並離開** 在背景執行緒停止，期間顯示 `Stopping rustermd… This can take up to 30 seconds.`，視窗不能關；停止成功才關。失敗時視窗留著、顯示原因，可以取消後用「僅關閉視窗（保留 Sessions）」離開。
- 看不出來的情況：停止不是由這一版送出（SIGTERM、0.6.2 的視窗或 CLI）。這時沒有紀錄：`rustermd` 沒有回應就顯示 **Rusterm cannot reach rustermd**；在被詢問途中結束就啟動新的，不在視窗內開分頁。0.6.2 會立刻移除 socket 並結束，新版因此立刻啟動新的 `rustermd`，仍在結束中的舊程式只靠續接前的檢查（#156）擋住。
- 停止之後才在分頁裡出現的程式，以及不是 `claude` 的背景工作，不在紀錄裡。
- 在舊分頁 shell 裡、與 shell 同一個 process group 而不理會 SIGHUP 的程式，會讓停止等滿 10 秒。有自己 process group 的背景工作（互動 shell 的 `&`）和沒有控制終端的程式，`rustermd` 不會等它們，也不會結束它們，停止之後可能仍在執行。
- `rustermd` 有在監聽但不回應時，視窗顯示 **Rusterm cannot reach rustermd**，不在本機另開 shell，避免同一個 Claude 對話被續接兩次。
- 限制：最壞情況下（兩次嘗試，各等 10 秒逾時）視窗約 20 秒才出現。

## 設計稿

視窗「Rusterm cannot reach rustermd」的畫面在 Claude Design 畫布 [Rusterm Design](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy) 中：

- [無法連線（逾時）](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Daemon-cannot-reach)
