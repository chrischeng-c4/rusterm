# 在 GitHub 上打包 DMG（#222）

2026-12-22 的決定：從 0.8.0 起，發行用的 DMG 由 GitHub Actions 建置，不在使用者的 Mac 上建置。先用 ad-hoc 簽章，不公證。只有 Apple 晶片（arm64）。

## 怎麼發版

1. `Cargo.toml` 的版本、`rush.pair` 的標籤與 commit 都已更新並合併到 `main`，CI 通過。改到這些檔案的 PR 標為 ready 時就會先打包一次 DMG。
2. 在那個 commit 建立標籤 `v<版本>` 並推送。
3. workflow `dmg` 建置、打包、檢查，然後建立**草稿** release，附上 `Rusterm-<版本>-arm64.dmg` 與 `.sha256`。
4. 使用者在草稿補上更新內容，然後發佈。workflow 不會發佈。

**不要自己建立 release**，不論是用 `gh release create` 還是網頁，等 workflow 建立草稿。先發佈的 release 不會得到 DMG（見下一節）。先建立的草稿會得到檔案，但沒有「未經公證、如何第一次開啟」的說明，要自己補上。

只想要 DMG、不發版時，在 Actions 頁面對任何分支手動執行 `dmg`，從該次執行的 artifact 下載（保留 14 天）。對標籤手動執行等於重跑該標籤。

## 推送標籤後失敗時

**不要移動或重建標籤。** 失敗時還沒有任何東西公開。先看是哪個 job 失敗：

    gh run list --workflow dmg --branch v<版本>
    gh run view <run id> --log-failed

**`draft release` 失敗，`dmg` 已通過**：DMG 已做好並檢查過，是同一次執行的 artifact，保留 14 天。

1. 暫時性的錯誤（網路、GitHub 故障）：只重跑失敗的 job。它使用同一個標籤、commit 與 artifact，不會重新建置。

       gh run rerun <run id> --failed

2. 重跑仍失敗，或腳本本身有錯：在本機用同一個腳本建立草稿。它使用自己的 `gh` 登入，保護也相同（核對 SHA-256、不更動已發佈的 release）。腳本有錯時先在 `main` 修好，再從 `main` 的 checkout 執行；標籤不用動。

       gh run download <run id> --name dmg --dir <新的空資料夾>
       GH_REPO=chrischeng-c4/rusterm ./scripts/draft-release.sh v<版本> <該資料夾>

草稿只做到一半時，兩種方式都會沿用它並換掉附檔。訊息說有多份草稿時，先在 Releases 頁面刪除不需要的那一份。

**訊息說 `<標籤> is already published`**：有人在 workflow 完成前就發佈了 release。腳本不更動已發佈的 release，所以重跑也會同樣失敗，而公開的 release 沒有 DMG。用上面第 2 點的 `gh run download` 取得檢查過的檔案。要不要補到已公開的 release 由使用者決定，決定後執行：

    gh release upload v<版本> <該資料夾>/Rusterm-<版本>-arm64.dmg <該資料夾>/Rusterm-<版本>-arm64.dmg.sha256

不要加 `--clobber`：已經有同名檔案時應該停下來。補上檔案後，也在說明加上「未經公證、如何第一次開啟」。

**`dmg` 失敗**：沒有可發行的 DMG。暫時性的錯誤同樣用 `gh run rerun <run id> --failed`，會重新建置。若是內容有錯，重跑沒有用，因為標籤指向的 commit 不會變；停下來由使用者決定怎麼處理。為了避免這種情況，打標籤前先確認要發行的 commit 已經有一次通過的 `dmg` 執行：

    gh workflow run dmg --ref main

## 三種觸發方式

| 觸發 | 建置與檢查 | artifact | 草稿 release |
| --- | --- | --- | --- |
| 標籤 `v*` | 有 | 有 | 有 |
| 手動（分支） | 有 | 有 | 沒有 |
| PR，只在改到打包相關檔案且不是草稿時 | 有 | 有 | 沒有，也沒有寫入權限 |

PR 觸發的理由：`workflow_dispatch` 要等檔案進了 `main` 才能用，所以合併前只能靠 PR 執行來驗證。之後也保留，因為打包腳本或配對一改，就會在打標籤之前看到 DMG 是否還做得出來。

草稿 PR 不打包，因為 macOS runner 很少（見 [ci.md](ci.md)）。標為 ready 時才執行。草稿需要時可以手動執行：`gh workflow run dmg --ref <分支>`。

## 步驟與檢查

1. 標籤必須是 `v` 加上 `Cargo.toml` 的版本，也必須等於 `rush.pair` 的標籤，否則在建置前停止（`scripts/release-check.sh`）。
2. `scripts/bundle-app.sh --stage-dir` 建置 App。它不安裝，也不向 Launch Services 註冊。
3. `scripts/package-dmg.sh` 打包。`hdiutil create` 在 runner 上有時回報 `Resource busy`，這時最多試 5 次；其他錯誤立刻停止。
4. `scripts/check-dmg.sh` 檢查**做好的 DMG**：從映像複製出來的 App 檢查一次，直接從唯讀映像執行再檢查一次（`scripts/check-app.sh`）。
   - 簽章完整，`Contents/Helpers/rush` 的 identifier 是 `com.faberline.rush`，兩個程式都只有 arm64。
   - 以空的家目錄與乾淨的環境執行 `rusterm --version --json`，回報的版本、rush 版本與 commit 都等於配對，而且 `dirty` 是 false。
   - 那個家目錄下只有一份 `rush`，位置正確，內容與 App 內的相同；`bin/current` 指向它，沒有 `rush.previous`。
   - 結束後沒有留下程序。
5. 標籤才有：`scripts/draft-release.sh` 把檔案放到草稿 release。

第 4 步也是 #207 的證明：測試用的建置沒有編入配對的 commit，只有真正打包的 App 才能顯示它使用自己的 rush。這個檢查不開視窗，所以**不包含**開啟視窗與分頁時取用 rush 的路徑。

rusterm 只等 rush 回報版本 0.5 秒，新複製的程式第一次啟動可能較慢。所以沒有拿到 rush 的版本時，會換一個新的空家目錄再試，最多 3 次。回報錯誤的版本不會重試。

## 安全

- 整個 workflow 預設只有 `contents: read`。只有建立草稿的 job 有 `contents: write`，它只對標籤執行，而且不編譯任何程式。
- 沒有使用 secret。action 都固定在 commit。標籤名稱經由環境變數傳入，不寫進 shell 指令。
- 不使用建置快取，發行檔不會含有其他執行留下的產物。
- 已發佈的 release 不會更動：同一標籤已發佈時停止。已有草稿時只換掉附檔，保留使用者寫的文字。查詢 release 失敗時也停止，不會當成「沒有 release」。

## 簽章與使用者會看到的事

App 是 ad-hoc 簽章，**沒有 Apple 公證**：

- 下載後第一次開啟會被 Gatekeeper 擋下。先試著開啟一次，再到「系統設定 → 隱私權與安全性」選「強制打開」。
- 每次更新後，macOS 可能重新詢問資料夾與通知等隱私權限，因為 ad-hoc 簽章每次建置都不同。

### 更新已安裝的 app：`rusterm update`

已經裝好 Rusterm 時，一般做法是 `rusterm update`：它下載發行的 DMG、核對、用自己的身分簽章、保留舊版再換上（見 [update.md](update.md)）。下面的手動步驟只給第一次安裝，或指令不能用的時候。

### 用自己的身分簽章後再安裝

想讓 macOS 在更新後保留權限時，在**取代**已安裝的 app **之前**，用自己的固定身分（預設 `Rusterm Local Signing`，以 `./scripts/create-signing-identity.sh` 建立一次）重簽從 DMG 拿出的 app。先結束 Rusterm，把 app 從 DMG 拖到一個暫存資料夾（不要直接拖到 Applications），然後：

```sh
APP="<暫存資料夾>/Rusterm.app"
codesign --force --identifier com.faberline.rush --sign "Rusterm Local Signing" "$APP/Contents/Helpers/rush"
codesign --force --sign "Rusterm Local Signing" "$APP"
codesign --verify --deep --strict "$APP"
```

不要用 `--deep` 簽章，它會換掉 rush 的 identifier（見 [bundled-rush.md](bundled-rush.md)）。驗證通過後再把它移到原本的安裝位置。每次更新都用同一個身分，macOS 只問一次。仍然沒有公證，第一次開啟的步驟相同。

簽章只在一個地方設定：`.github/workflows/dmg.yml` 開頭的 `RUSTERM_SIGN_IDENTITY`。目前的值是鑰匙圈裡不存在的名稱，所以 `bundle-app.sh` 改用 ad-hoc。之後要用固定的身分時，先把憑證匯入 runner 的鑰匙圈，再改這個值。公證是另外的步驟。屆時也要更新本節與 `scripts/draft-release.sh` 寫入草稿的說明。
