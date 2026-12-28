# `rusterm update`：用一個指令安裝最新版（#461）

手動安裝時漏掉簽章，macOS 之後就不停詢問資料夾權限（#458、#459）。這個指令讓每次安裝都走同樣的步驟。

## 指令

    rusterm update [--check] [--yes] [--version X.Y.Z]

`rusterm upgrade` 完全相同，說明文字只列 `update`。

| 參數 | 作用 |
| --- | --- |
| `--check` | 只顯示目前版本與最新版本，不下載、不改任何東西 |
| `--yes` | 不詢問版本的問題 |
| `--version X.Y.Z` | 安裝指定版本，可以是舊版，也可以是目前版本（重裝一次）。最舊 0.8.0 |

結束碼：`0` 已更新、沒有新版、或 `--check` 查到答案；`1` 停止或失敗，訊息說明哪些東西改了、哪些沒改；`2` 參數錯誤。

## 更新哪一個 app

更新**執行這個指令的那個 app**（先解開 `~/.local/bin/rusterm` 之類的連結）。它必須是 `<名稱>.app/Contents/MacOS/<執行檔>`，`Info.plist` 的 bundle id 是本通道的。以下情況停止，什麼都不改：

- 不是從 app 執行（例如 `cargo run`）。
- app 在唯讀位置：DMG 裡，或 macOS 的隨機位置（App Translocation）。
- app 所在的資料夾不能寫。指令不使用 `sudo`，也不詢問密碼。
- app 是更新保留下來的副本（在本通道資料夾或任何 `previous.noindex` 之下），不是安裝的那一份。
- app 與本通道的資料夾不在同一個磁碟區，或磁碟區不支援一次交換（見步驟 7）。

用 DMG 安裝的人，app 通常在 `/Applications`，而且 `PATH` 上沒有 `rusterm`（#213）。第一次要輸入 `/Applications/Rusterm.app/Contents/MacOS/rusterm update`。`~/Applications` 與 `/Applications` 各有一份時，指令只更新執行中的那一份，並說另一份在哪裡。

兩個通道（`Rusterm`、`Rusterm Preview`）各有自己的 app、bundle id、執行檔、指令連結與資料夾；一個通道的指令不讀寫另一個的任何路徑。Preview 沒有發行檔：`rusterm-preview update`（含 `--check`）說明這一點，結束碼 `1`，不改任何東西，也不從正式版的 DMG 改造出 Preview。

## 步驟

步驟 1 到 6 不改任何已安裝的東西。失敗時刪除本次的暫存資料夾就結束。

同一通道同時只有一個更新（資料夾裡的鎖，程序結束時自動釋放）。

### 1. 查版本

- 問 `https://api.github.com/repos/chrischeng-c4/rusterm/releases/latest`（草稿與 pre-release 不算）。`--version` 時不問最新版，直接用該標籤。
- 回答只取標籤，必須是 `vX.Y.Z`。**其他網址都由程式用固定的前綴與這個標籤組成**，不使用回答裡的任何網址。
- 目前版本讀 `Info.plist`，顯示的是 build（版本加 commit，例如 `0.9.3+1a2b3c4`）。只比版本號：不比最新版舊就結束（`Nothing new`）。自己在本機建置的同版本 commit 可能不同，看得到 build；`--version 0.9.3` 安裝發行的那一個。上一次更新中斷、還有步驟沒做完時，任何一次執行（`--check` 除外）都先做完並印出它的回報，才繼續（見下面的中斷表）。
- 這裡顯示版本與更新內容的連結。`--check` 到此結束。

### 2. 檢查誰在呼叫，以及簽章身分

**代理呼叫**：以下任一成立就算。沒有 `--yes` 時停止，什麼都不改，並印出使用者要自己輸入的指令。在 Claude Code 裡用 `! …` 開頭的那一行也算代理（沒有終端機，上層是 `claude`），所以訊息要說兩個可行的方法：在 Claude Code 裡輸入 `! rusterm update --yes`，或在終端機輸入 `rusterm update`。

- stdin 或 stdout 不是終端機；
- 環境有 `CLAUDECODE`；
- 上層程序裡有 `claude`、`codex` 或 `agy`；
- 在 Rusterm 分頁裡，而那個分頁的程式是代理（`RUSTERM_SESSION_ID` 問視窗）。

**簽章身分**：`RUSTERM_SIGN_IDENTITY`，否則 `Rusterm Local Signing`。用 `security find-identity -v -p codesigning` 查。沒有時，說明後果（更新後 macOS 會重新詢問權限，而且可能反覆詢問）與建立方法，然後詢問。指令不建立身分，也不改鑰匙圈。**`--yes` 不回答這一題**：一定要有人在終端機回答，代理呼叫時直接停止。

接著問版本的問題（`--yes` 跳過）。兩個問題都在下載之前。回答不是 `y` 就結束。

### 3. 下載與核對

- 資料夾所在的磁碟剩不到 500 MB 時先停。
- 用 `/usr/bin/curl`：`-q`（不讀使用者的 `~/.curlrc`）、`--proto =https`、`--proto-redir =https`、有大小與時間上限；只傳遞代理伺服器的設定。
- 下載 `Rusterm-X.Y.Z-arm64.dmg` 與 `.sha256` 到 `<本通道資料夾>/update.noindex/`。
- `.sha256` 的檔名與 SHA-256 都要相符，之後才掛載。
- 另外從固定網址 `https://raw.githubusercontent.com/chrischeng-c4/rusterm/vX.Y.Z/rush.pair` 取得配對。

### 4. 檢查映像裡的 app

`hdiutil verify`，再以 `-readonly -nobrowse -noautoopen` 掛到暫存資料夾。**不執行裡面的任何程式**，只讀檔案：

- `Rusterm.app` 是普通資料夾，不是連結；
- bundle id、名稱、執行檔名是本通道的；
- `CFBundleShortVersionString` 是要的版本；
- `Contents/Helpers/rush` 與執行檔是普通檔案；
- `Contents/Resources/rush.sha` 等於 `rush.pair` 的 commit，`rush.pair` 的標籤是 `vX.Y.Z`。

通過後用 `ditto` 複製到暫存資料夾，卸載映像。curl 下載的檔案沒有 quarantine 屬性，所以更新後的 app **不經過 Gatekeeper 的第一次開啟檢查**。信任的依據是 HTTPS 與 GitHub 上的 release；`.sha256` 只防下載損壞，不證明來源。

### 5. 簽章

順序固定（[bundled-rush.md](bundled-rush.md)）：

1. `codesign --force --identifier com.faberline.rush --sign <身分> …/Contents/Helpers/rush`
2. `codesign --force --sign <身分> …/Rusterm.app`（不用 `--deep`）
3. `codesign --verify --deep --strict …`
4. `codesign -d -r-` 看 app 與 rush 的 requirement，不得含 `cdhash`。

沒有身分而使用者答應繼續時，保留 DMG 的 ad-hoc 簽章，只做第 3 步。有固定簽章的 `~/.local/bin/rush` 不換成 ad-hoc 的那一個，並說明。

鑰匙圈第一次使用金鑰時，macOS 可能自己跳出詢問視窗；指令不代答。拒絕或失敗就停止。

### 6. 執行新程式核對

用空的暫存家目錄與乾淨的環境執行暫存區裡的 `rusterm --version --json` 與 `Helpers/rush --version --json`：版本、rush 版本與 commit 等於配對，`dirty` 是 false。同時記下新版的 `rustermd_protocol`。

`~/.local/bin/rush` 需要更新時，先把新檔放成同一資料夾的暫存檔（磁碟滿之類的問題在交換前就會發現）。

### 7. 保留舊版，一次換上新版

- 把 `workspaces.json` 複製到舊版的保留位置（權限 `0600`）。
- 比較舊 app 與新 app 的 requirement。不同，或舊的是 `cdhash`，回報時說 macOS 會再問一次權限，而且需要全部停止一次。
- 寫下 `update.pending`（先寫暫存檔再改名），放在本通道資料夾，不在暫存資料夾裡。它記錄新 app 是哪一個、舊版要放哪裡、還有哪些步驟；最後一步做完才刪除。
- `renamex_np(暫存的新 app, 已安裝的 app, RENAME_SWAP)`：一個系統呼叫交換兩個資料夾。任何時間點中斷，安裝位置上不是舊版就是新版。不寫入任何執行中的檔案。
- 交換後，舊版在暫存位置，再改名到保留位置。

執行中的視窗與 `rustermd` 繼續使用原來的檔案。**舊版不能在還有程序從它執行時刪除**，否則 macOS 無法核對它的簽章。

保留位置是 `<本通道資料夾>/previous.noindex/<build>/Rusterm.app`，名稱以 `.noindex` 結尾，Spotlight 不索引（macOS 的慣例，沒有另外驗證）。保留上一版一份；更舊的只有在沒有程序從它執行時（`proc_pidpath`）才刪。這裡保留資料夾而不是 ZIP，因為還在執行的舊 `rustermd` 與視窗要從原樣的 bundle 讀檔與通過簽章核對。

交換後讓 Launch Services 認得新版：對暫存與保留位置的舊版執行 `lsregister -u`，再對安裝位置執行 `lsregister -f`（與 `bundle-app.sh` 同一個程式）。核對方式：向 `NSWorkspace` 查本通道 bundle id 會開啟哪一個路徑（`open -b` 用的就是它）。結果在更新用的資料夾裡時，回報警告並說明路徑；是另一份安裝（例如 `~/Applications`）時只說明。

### 8. `rusterm` 與 `rush` 指令

- `~/.local/bin/rusterm`（Preview 是 `rusterm-preview`）：已經是指向本 app 的連結時，路徑沒變，不用動。不存在時建立連結。是別的東西時不動，並說明。建立失敗時只警告，繼續後面的步驟。
- `~/.local/bin/rush`（只有正式版）：只有旁邊有 `rush.sha`（表示是 Rusterm 裝的）才更新。複製新 app 裡簽好章的 rush；commit 不同時，舊的存成 `rush.previous`，並印出它的路徑；改名換上，寫 `rush.sha`。不存在時不安裝；不是 Rusterm 裝的時不動並說明。分頁用的是 app 內的副本，不受它影響。**沒有新版時不動 `rush`**（可能是使用者自己建置的），只在 `rush.sha` 與 app 的不同時說明；例外是上一次更新中斷在這一步。
- 換 rush 失敗時，`rush` 與 `rush.previous` 放回原樣，app 交換回舊版，回報失敗。

### 9. 說還要做什麼

指令**不停止分頁，不重新啟動視窗或 `rustermd`，不對任何程序送 signal**。

| 情況 | 訊息 |
| --- | --- |
| 沒有視窗與 `rustermd` 在執行 | 開啟 Rusterm 即可 |
| `rustermd` 的協定與新版相同，簽章的 requirement 也相同 | 「Restart Rusterm」就夠；`rustermd` 到下次全部停止前仍是舊版 |
| 新 app 的 requirement 與舊 app 不同（或舊的是 `cdhash`） | 需要全部停止一次，macOS 會再問一次權限 |
| 協定不同，或執行中的 `rustermd` 的 requirement 與新版不同（`codesign -d -r- +<pid>`），或讀不到 | 需要 ⌘Q「全部停止並離開」一次 |

**例外：從 0.9.2 或更早升到 0.9.3 以上（shims 移到 `~/.<通道>/rush`）**（#456）。shim 資料夾由執行中的 `rustermd` 決定，所以「Restart Rusterm」之後，新開的 `agy` 分頁仍然不能執行指令。要全部停止一次（所有分頁結束），再啟動，新開的 `agy` 分頁才會用新位置。`rusterm update` 從 0.9.3 才有，所以這次升級不會由它印出下一步。

**從 0.9.2 升級時保住 `agy` 對話**（#412）。0.9.2 不存 `agy` 的對話 id；讀 id 的是視窗，不是 `rustermd`。所以順序是：

1. 在 0.9.2 按 ⌘Q，選「僅關閉視窗（保留 Sessions）」。
2. 從 DMG 安裝新版並開啟，**等約 10 秒**。新視窗讀出每個 `agy` 分頁的對話並存檔，沒打開過的分頁也會（實測：0.9.2 的 `rustermd` 上約 1.3 秒，沒有升級頁面或對話框）。
3. 再按 ⌘Q，選「全部停止並離開」，然後開啟。Claude 與 `agy` 的對話會接回。

沒送出過訊息的 `agy` 沒有東西可接回；使用共用伺服器的 `agy` 讀不到 id。`rusterm tab list --json` 的 `agy_comes_back` 是 `false` 的分頁接不回來。

另外：

- 需要全部停止時，列出對話不會自動接回的 `agy` 分頁（#412）：`tab.list` 的 `agy_comes_back` 是 `false` 的那些（沒有 `agy` 的分頁是 `null`）。有存到 id 的、以及確定還沒送出任何訊息的不列；舊版視窗沒有這個欄位，全部列出。只看得到目前 profile 的分頁，所以說明看的是哪一個 profile；全部停止會結束所有 profile 的分頁。問不到視窗時說無法列出。
- Rush daemon 仍是舊版時（#406），說明並指向 [rush-upgrade.md](rush-upgrade.md#從-091-或更早的-daemon-第一次切換)。指令不對它送 signal。

## 在某一步中斷或失敗時

| 位置 | 留下什麼 | 下一次執行 |
| --- | --- | --- |
| 1、2 查版本與詢問 | 沒有改變 | 重新開始 |
| 3、4 下載與掛載 | `update.noindex/` 裡的部分檔案，可能有掛著的映像。正常失敗時指令自己卸載與刪除 | 先卸載、清掉殘留 |
| 5、6 簽章與核對 | 同上；已安裝的 app 沒變 | 同上 |
| 7 交換前 | 舊版仍安裝著 | 同上 |
| 7 交換後、改名前 | 新版已安裝；舊版在暫存位置 | 移到保留位置，再做完剩下的步驟 |
| 7、8 交換後的任一步 | app 是新版；rush、Launch Services 可能還沒做 | 做完剩下的步驟，回報與正常更新相同。之後有更新的版本或 `--version` 時，接著照常進行 |
| 9 訊息 | 安裝已完成 | `Nothing new` |

`update.pending` 讀不到或不見，而暫存位置還有 app 時，無法判斷它是不是舊版：保留它、說明位置，之後的更新也不刪它。

中斷的更新只有在安裝位置仍是那一版（資料夾、版本號、`CFBundleVersion`、`rush.sha` 的 commit 都符合）時才補做。`bundle-app.sh` 寫進同一個資料夾，換了版本就丟掉舊的紀錄。代理沒有 `--yes` 時不補做，什麼都不改。補做時換不了 `~/.local/bin/rush` 只列為警告，其餘照做。補做之後又停下或被拒絕時，訊息寫 `No new version was installed`。清理失敗時保留紀錄；更新已成功時照常回報，清理的問題列為警告。取得鎖之後重讀目前版本，另一次執行已經裝好時就是 `Nothing new`。

沒有網路：停在步驟 1 或 3。磁碟滿：停在步驟 3 至 7 的某一步，安裝位置不變。

## 使用者看到的文字（範例）

    $ rusterm update
    Installed: Rusterm 0.9.3+1a2b3c4  (/Applications/Rusterm.app)
    Newest:    Rusterm 0.9.4
    Notes:     https://github.com/chrischeng-c4/rusterm/releases/tag/v0.9.4
    Update now? [y/N] y
    Downloaded, checksum OK.
    The app in the image is the one of the release.
    Signature OK.
    Installed Rusterm 0.9.4. The old app is kept at
      /Users/me/Library/Application Support/rusterm/previous.noindex/0.9.3+1a2b3c4/Rusterm.app
    Updated ~/.local/bin/rush.

    Next: quit with ⌘Q and choose "全部停止並離開" once, then open Rusterm.
    Why: the rustermd that runs now has another signature or protocol than the new app.
    These tabs do not resume their conversation: review (agy)

`--version` 時第三行的開頭是 `Asked:`。

沒有簽章身分時：

    Signing:   no identity "Rusterm Local Signing" in the keychain.
    Without it the app stays signed ad hoc: macOS asks again for folder and
    notification permissions, and can keep asking while rustermd is older.
    To make one (once): scripts/create-signing-identity.sh in the Rusterm repository.
    Install without it? [y/N]

代理呼叫時：

    Nothing was changed: this was run by an agent or without a terminal.
    If you are an agent, ask the user to type this; do not run it yourself.
    In Claude Code, type:  ! rusterm update --yes
    In a terminal, type:   rusterm update

其他：

    Nothing new: Rusterm 0.9.4+1a2b3c4 is installed.
    To install the published 0.9.4 again:
      rusterm update --version 0.9.4
    Nothing was changed: the checksum of the download does not match.
    Nothing was changed: cannot get an answer from GitHub.

## 測試

流程在 `src/update.rs`，`curl`、`hdiutil`、`codesign`、`security`、`lsregister` 的路徑、家目錄與安裝的 app 由呼叫者傳入，詢問人與查系統也由呼叫者做（`src/update_cli.rs`）。執行檔傳固定值；測試傳替身與自己的家目錄。**發行的程式沒有任何環境變數可以改網址或這些工具。**

另有一個預設略過的測試，對已發佈的 release 做一次完整的更新，只寫入暫存資料夾，不碰鑰匙圈與 Launch Services：

    cargo test --lib published_release -- --ignored

沒有測到的部分：用真實的身分簽章（要用鑰匙圈）、`lsregister` 與 `NSWorkspace` 的實際結果、Spotlight 是否索引 `.noindex` 資料夾、問視窗與 `rustermd` 的那一段。

## 不做的事

停止分頁、重新啟動、建立簽章身分、改鑰匙圈、詢問密碼、自動檢查新版、App settings 裡的按鈕（看得到的改動，需要先有設計）。
