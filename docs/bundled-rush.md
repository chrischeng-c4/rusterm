# App 內附的 Rush（#207）

2026-12-22 的決定：配對的 `rush` 是 `Rusterm.app` 的一部分。安裝 Rusterm（包含從 DMG 安裝）就有 `rush`。本文寫下 issue 列出的待定事項與理由。

## 放在哪裡與怎麼簽章

- App 內路徑：`Rusterm.app/Contents/Helpers/rush`（Preview 相同）。`Helpers` 是 bundle 內放輔助執行檔的位置，也不會與 `Contents/MacOS` 的主程式混在一起。
- 先以固定 identifier `com.faberline.rush` 簽 `rush`，再簽 app。簽 app 時**不用** `--deep`：`--deep` 會重新簽內層程式，把 identifier 換掉。
- 同一個 app 的 `Contents/Resources/rush.sha` 記錄 `Helpers/rush` 的 commit（放在 `Resources`，因為 `Helpers` 只能放可簽章的程式）。安裝時先移除舊的 `rush.sha`，換好 rush 後才寫入新的，所以換到一半的 app 不會被當成完整的配對。
- rush 先在暫存資料夾簽章與核對，通過後才開始更動 app；失敗時既有的 app 不變。
- 所有建置通道（正式版、`--app-only`、`--preview`、`--stage-dir`）都從 `rush.pair` 建置 rush、核對版本與 commit 後放進 app。`--app-only` 與 `--preview` 現在只表示「不安裝 `~/.local/bin/rush`」。
- 正式版安裝仍然安裝 `~/.local/bin/rush`，供 Rusterm 以外使用。

## 分頁用哪一個 shell

順序：`RUSTERM_SHELL`、app 內的 rush、`~/.local/bin/rush`、`PATH` 上的 `rush`、`$SHELL`。所以配對一定相符。結果：之後手動更新 `~/.local/bin/rush` 不再影響 Rusterm 的分頁。

### 分頁使用的是一份穩定的副本

分頁、shim 與 `rush --daemon` 不直接指向 app 內的檔案，而是指向它的副本：

    ~/.<通道>/rush/bin/<rush commit>-<程式內容 sha256 前 12 碼>/rush

視窗啟動時從 `Contents/Helpers/rush` 複製一次，之後同一個程序的分頁都用這一份，不再讀 app 內的檔案。所以執行中更新或移動 app，舊視窗的新分頁仍用它自己的配對，更新後的 rush 要等 Rusterm 重新啟動才使用。啟動時複製失敗，下次開分頁再試。同一資料夾寫 `rush.sha`。資料夾名含內容的雜湊，所以同一個 commit 但簽章不同的程式有各自的資料夾，**既有的副本永遠不會被取代**。每次開分頁前：

- 寫入暫存名稱後改名（原子）；改名前先 `fsync`。
- 核對副本內容的 sha256 與 app 內的程式相同，不符就拒絕（不覆寫），改用順序中的下一個。
- `bin/`、副本資料夾必須是本人的普通資料夾、不是連結、其他帳號不能寫入；副本若是連結也拒絕。
- commit 必須是 40 碼小寫十六進位（來自建置時的配對），而且 app 的 `Contents/Resources/rush.sha` 在讀取程式前後都必須是同一個 commit，否則拒絕。
- 兩個程序同時第一次建立資料夾時，後到的使用已建立的資料夾，照樣通過上面的檢查。

原因：

- **更新 app 時仍有分頁在跑**：舊分頁的路徑不會消失、也不會換成別的檔案。覆蓋安裝或拖曳取代 app 都不影響它。
- **直接從 DMG 或 macOS 的隨機唯讀位置（App Translocation）啟動**：app 的路徑不穩定，副本的路徑不變，退出 DMG 後分頁仍可用。
- 只複製檔案內容，副本不帶 quarantine 屬性；這份檔案來自使用者已經開啟、簽章完整的 app。

舊版本的副本不自動刪除，因為舊分頁可能仍在使用。每份約 4–5 MB（macOS 版 rush 0.7.1 為 4.3 MB），每次升版多一份。以固定身分簽章時，同一版本在本機重新安裝也可能多一份，因為簽章可能改變檔案內容。清理另開 issue（#212）。複製失敗時（例如磁碟已滿）寫一行訊息到 stderr，改用順序中的下一個。不在 app bundle 內執行（`cargo run`）時沒有內附的 rush，順序與以前相同。

### daemon 換版

沿用現有的版本協調（[rush-upgrade.md](rush-upgrade.md)）：daemon 閒置時交接，失敗時退回。為此每個副本資料夾另放 `rush.previous`（指向上一個使用的副本，`bin/current` 記錄目前的副本）；每次準備副本時依 **commit**（不是檔案內容）重新決定：

1. 目前的副本是另一個 commit：上一版就是它（包含 A → B → A）。
2. 目前的副本是同一個 commit、不同簽章：沿用它的上一版。
3. 還沒有上一版：取 `~/.local/bin/rush` 或 `~/.local/bin/rush.previous` 中，回報的 commit 與新版不同的那一個。無法回報 commit 的檔案不採用。依序詢問，輪到的那一個沒有及時回答時，這次不寫 `rush.previous`，也不改用較舊的那一個，下次啟動再問一次（#338）。上次複製中斷時也走這一步。

找不到相符的上一版時，面板顯示 Restart required，舊 daemon 照常工作，不會停止或失敗。

已知限制：每份副本只記一個上一版（`src/app_rush.rs` 的 `keep_previous`）。daemon 執行 A 且一直忙碌，期間連續更新到 B 再到 C 時，C 的上一版是 B，與執行中的 A 不符，面板顯示 Restart required。A 照常工作。

處理方式：這裡的 daemon 是這個通道的 `rush --daemon`，**不是 rustermd**；停止 rustermd 會結束所有分頁。

1. 等所有分頁的命令都執行完，並確認 Rush 面板的 Gate 沒有執行中或排隊的工作。
2. 從 `~/Library/Application Support/<通道>/rush/daemon.pid`（路徑太長時是 `~/.<通道>/rush/daemon.pid`）取得 PID，用 `ps -ww -p <PID> -o command` 確認是 `rush --daemon --dir <該資料夾>`；由自動換版啟動的 daemon 是 `rush --daemon --candidate --dir <該資料夾>`。`-ww` 避免長路徑被截斷。
3. 執行 `kill <PID>`（SIGTERM，不要用 `-9`）。daemon 會先存下統計再結束，分頁不受影響。
4. 有 rush 分頁在執行時，約 2 秒內會以目前的版本重新啟動 daemon。分頁由 rustermd 執行時，不需要開著視窗。

## 分頁裡輸入 `rush`

shim 資料夾加上 `rush` 連結，指向分頁使用的同一份程式。Rush 啟動時固定把 `RUSH_SHIM_DIR` 放在 `PATH` 第一位（即使 login shell 之後又前置 `~/.local/bin`），所以分頁裡的 `rush` 就是分頁的 shell，Rush 不需要修改。開新分頁後 shim 指向最新的版本，與現在原地升版時一樣。

尋找 `PATH` 上的 `rush` 時略過 rusterm 兩個通道的 shim 資料夾，避免 shim 指向自己。只依位置（`~/.<通道>/rush/shims`，以及 0.9.2 以前的 `~/Library/Application Support/<通道>/rush/shims`）辨認；使用者自己的資料夾即使有 `rush-agent` 也不略過。

## `rusterm` 指令

不在本次範圍，另開 #213。從原始碼用 `scripts/bundle-app.sh` 安裝時會建立 `~/.local/bin/rusterm`（Preview 為 `rusterm-preview`）連結，但 DMG 安裝後 `rusterm` 不在 app 外的 `PATH` 上，與現在相同；分頁內也沒有。

## 授權文字

`Contents/Resources/Licenses/`：

- `rusterm-LICENSE`、`rush-LICENSE`（兩者皆 MIT）。
- 內嵌字型的授權：`assets/fonts/` 的 OFL 文字，以及 Surface 的 Noto CJK 與 Tuffy（隨 crate 的 `assets/` 一起收集）。
- 相依 crate 內嵌的資料：`licenses/embedded-data.txt` 列出 crate 與它的 repo 內的 `third-party/` 資料夾，目前是 Surface 的 Material Symbols 圖示與 AndroidX Loading Indicator 輪廓（皆 Apache-2.0），文字併入 `THIRD-PARTY.txt`。列出的資料夾沒有授權文字、或 repo 的 `third-party/` 出現沒列出的資料資料夾時，打包停止。
- `THIRD-PARTY.txt`：打包時依 `cargo metadata`（只含實際連結的一般相依）收集 Rusterm 相依 crate 的 `LICENSE*`／`COPYING*`／`NOTICE*`，相同文字合併。git checkout 內的 workspace crate 往上找到 repo 根目錄的授權檔。
- `rush-THIRD_PARTY_NOTICES`：Rush tag 根目錄的清單，原樣放入（Rush 的 CI 保證每個連結的套件都有文字）。沒有這個檔案的 Rush（0.8.0 之前）改由同一個程式從它的 `cargo metadata` 產生。
- **有 crate 找不到授權文字時，打包停止**，訊息列出 crate 名稱與版本；不會默默略過。`cargo metadata` 沒有根套件時也停止，避免產生空的清單。

已知缺口：Rust 標準函式庫靜態連結的 crate 與 Unicode 資料沒有逐項列出。Rush 在 0.8.0 補齊（rush #192）；Rusterm 的部分用同樣方式補齊，補齊前以本段說明。

理由：散布二進位檔時，MIT、Apache、OFL 等都要求附上原文。

## 二進位檔不含建置者的路徑

- 建置 rusterm 與 rush 時以 `--remap-path-prefix` 改寫家目錄、`CARGO_HOME`、Rusterm 的 checkout 與 Rush 原始碼資料夾（透過 `CARGO_ENCODED_RUSTFLAGS`，路徑含空格也可；使用者的 `RUSTFLAGS` 保留），C 程式碼以 `-ffile-prefix-map`（路徑含空格時略過）。
- Rush 必須從乾淨的 git checkout 建置（它的 `build.rs` 讀 `git rev-parse` 與 `git status`）；`rush.pair` 的流程本來就是這樣，驗證 `dirty=false`。
- 簽章前檢查兩個執行檔：含有家目錄、`CARGO_HOME`、checkout 的實際路徑（`/tmp` 與 `/private/tmp` 兩種寫法都查）就停止，包含 `--skip-build` 使用的舊檔案。只查建置者的真實路徑，不查 `/Users` 這種字面字串（Rush 的原始碼裡就有）。
- `package-dmg.sh` 檢查家目錄、`CARGO_HOME` 與執行它的 checkout（建置時若另以 `RUSTERM_DIR`、`RUSH_DIR` 指定，也一併檢查），並要求 app 內有 `Contents/Helpers/rush`、`rush.sha` 與授權文字，所以沒有這次修正的舊 app 不能進 DMG。

## 測試用的 Rush 版本

測試與開發用的 Rush 版本就是 `rush.pair` 記錄的 Rush v0.9.5。

## 使用者看得到的文字（2026-12-22 已核准）

| 位置 | 之前 | 現在 |
|---|---|---|
| 分頁上方的提示 | rush was not found at ~/.local/bin/rush or on PATH. This tab uses {shell}. | rush was not found in the app, at ~/.local/bin/rush or on PATH. This tab uses {shell}. |
| 開分頁失敗的錯誤 | no rush in ~/.local/bin/rush or on PATH, … | no rush in the app, in ~/.local/bin/rush or on PATH, … |

版面與元件不變。
