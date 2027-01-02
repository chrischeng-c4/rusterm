---
name: rusterm
description: 在 macOS 建置、安裝、升版、打包 DMG 或整理重複的 Rusterm 終端 App，區分正式版 Rusterm 和 Rusterm Preview 測試版。適用於本機發版、回復、關閉或保留 rustermd 終端等要求。一般分頁操作與 Claude 帳號設定不需此技能。
---

# Rusterm 發版

在使用者指定的 Rusterm Rust checkout 操作。若從全域技能連結進入，解析本檔的實體路徑即可找到 `skills/rusterm/` 上兩層的專案根目錄。先核對 `Cargo.toml` 的 package name、工作樹狀態，以及 [AGENTS.md](../../AGENTS.md) 的通道表。若目前分支的腳本不同，先查看 `./scripts/bundle-app.sh --help`。

## 選擇通道與範圍

- 「正式版、上版、升正式版」對應 `~/Applications/Rusterm.app` 和 `~/.local/bin/rusterm`。只要測試或 Beta 時用 `~/Applications/Rusterm Preview.app` 和 `~/.local/bin/rusterm-preview`。不要為分支、Profile 或版本號另外安裝 App。
- 只要求建置或 DMG 時，採用暫存打包。明確要求安裝才更動 Applications。保留未提交的修改，說明本機建置是否包含這些變更。本機升版不代表獲准推送、發佈或變更其他專案。
- 從明確的執行檔路徑查 `--version --json` 和 `daemon status`。辨識使用中的 socket、daemon PID 和終端數。若狀態查詢失敗，核對程序與 socket，避免將協定不相容誤判為沒有工作。確認使用者有授權停止對應終端後，才用該版本的 `daemon stop --socket <已核對路徑>`。避免用名稱批次殺程序。不要自行登入、讀取金鑰或輸出終端內容。

## 發行用的 DMG

GitHub Actions 的 workflow `dmg` 建置發行用的 DMG，不在本機建置。簽章設定在 `.github/workflows/dmg.yml` 開頭的 `RUSTERM_SIGN_IDENTITY`。細節見 [docs/release-dmg.md](../../docs/release-dmg.md)。

1. 確認 `Cargo.toml` 的版本與 `rush.pair` 相符，而且要發行的 commit 在 `main` 上、已跑過完整的 clippy 與測試（`./scripts/check-local.sh` 或 `gh workflow run ci --ref main`，見 [docs/ci.md](../../docs/ci.md)）。先用 `gh workflow run dmg --ref main` 確認這個 commit 做得出 DMG。
2. 使用者同意後，建立並推送標籤 `v<版本>`。不要自己建立 release：先發佈的 release 不會得到 DMG。
3. 等 workflow 完成。它檢查 DMG 內的 App，然後建立草稿 release。失敗時不要移動標籤，依 [推送標籤後失敗時](../../docs/release-dmg.md#推送標籤後失敗時) 處理；重跑會換掉草稿的附檔，不會更動已發佈的 release。
4. 在草稿補上更新內容，由使用者發佈。保留「未經公證、如何第一次開啟」的說明。

只要 DMG、不發版時，用 `gh workflow run dmg --ref <分支>`，再從該次執行下載 artifact。下面的本機打包用於測試版，或沒有推送的修改。

## 建置、安裝與回復

1. 正式版升級前，將現有 App 和該通道的 `workspaces.json` 備份到使用者私有的版本目錄。用 `ditto -c -k --sequesterRsrc --keepParent "$app" "$backup/Rusterm.zip"` 保留 bundle。驗證 ZIP 可解開且簽章有效。工作區備份含私人路徑，限制擁有者存取。
2. 在專案根目錄依需求使用下表。沿用專案指定的 Rust toolchain。若 sccache 被沙箱阻擋，可為這次建置設定 `RUSTC_WRAPPER=`。只有確認 release binary 來自預期工作樹時才用 `--skip-build`。

| 需求 | 正式版 | Preview |
| --- | --- | --- |
| 安裝 App（內附配對的 Rush，不動 `~/.local/bin/rush`） | `./scripts/bundle-app.sh --app-only` | `./scripts/bundle-app.sh --preview` |
| 只建置與簽章 | `./scripts/bundle-app.sh --stage-dir "$stage"` | `./scripts/bundle-app.sh --preview --stage-dir "$stage"` |
| 封裝已安裝的 App | `./scripts/package-dmg.sh` | `./scripts/package-dmg.sh --preview` |
| 封裝暫存的 App | `./scripts/package-dmg.sh "$stage/Rusterm.app"` | `./scripts/package-dmg.sh --preview "$stage/Rusterm Preview.app"` |

每個通道的 App 都內附配對的 Rush（`Contents/Helpers/rush`）和授權文字，打包前檢查執行檔不含建置者的路徑；`package-dmg.sh` 會拒絕缺少這些的舊 App，所以 DMG 要用新的暫存 App 打包。為 `stage` 選本次專用的隱藏或 `.noindex` 暫存目錄。打包後移除本次產生的暫存副本。裸跑 `bundle-app.sh` 也會更新共用 Rush，只有使用者要求一起升級時才用。Preview 升正式版要重新依正式版規格打包，直接更改外層檔名會留下錯誤的識別碼與資料路徑。

3. 檢查 `Info.plist` 的名稱、識別碼和執行檔，執行 `codesign --verify --deep --strict`，再核對 CLI 連結和版本。DMG 用 `hdiutil verify` 驗證，可唯讀掛載檢查內容後卸載。簽章使用 `--print-sign-identity` 顯示的身分，顯示 `adhoc` 時先告知使用者，重裝後 macOS 會再次詢問權限。兩種本機簽章都未經 Apple 公證。使用者要求保持關閉時，別啟動 GUI 或 daemon。
4. 若更新失敗，保留原始備份，依同一通道回復 App 與 CLI。資料格式已升級時先另存新資料，再按需還原對應版本的狀態檔。回報實際安裝、備份、DMG 路徑，以及是否有執行中的舊服務。

## 清理重複 App

用 `mdfind`、LaunchServices 的 `lsregister -dump`、實際檔案與執行中的路徑交叉檢查。區分使用中的安裝、開發產物、掛載的 DMG 和備份。對已確認的多餘副本逐一 `lsregister -u`，以 ZIP 或不索引的目錄保存。只對保留的安裝執行 `lsregister -f`，再確認 Spotlight 與 Dock。清理時保留工作區、Claude 設定、憑證及沒有授權變動的執行中工作。
