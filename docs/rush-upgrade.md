# Rusterm 與 Rush 升級

## 配對的 Rush 版本

Rusterm 與 Rush 的配對記錄在根目錄的 `rush.pair`，只有兩行：

    tag=v0.9.4
    commit=aba32d7cb8bc9ece6a256b253914de065d1e711e

- `tag` 是 Rush 的發行標籤，`commit` 是該標籤指向的完整 commit id。比對的是標籤指向的 commit，不是標籤物件，所以輕量標籤與附註標籤都能用（`git rev-parse <tag>^{commit}` 的結果）。
- 改配對是一般的 pull request。升版的 PR 必須同時更新 `rush.pair`，而且 Rush 自己的 Cargo 版本也要是同一個號碼。
- **從 0.7.0 起，兩者使用同一個版本號。** Rusterm `0.X.Y` 對應 Rush `v0.X.Y`，`tag` 必須等於 `v` 加上 Rusterm 的版本，腳本不符時拒絕安裝。在 0.7.0 之前，`tag` 直接寫出 Rush 標籤。目前的配對是 `v0.9.4`。
- 兩個 repo 都以同一個號發行，即使其中一方沒有其他改動。順序是先為 Rush 打標籤（在 Rush 的 `main` CI 通過後），再在 Rusterm 記錄 commit 並發行。
- 已發布的標籤不移動。Rush 需要修正時，兩邊一起發下一個版本號。
- 通訊協定版本（`protocol_version`）獨立於版本號，只在通訊協定改變時增加。

## 安裝流程

`scripts/bundle-app.sh` 不需要使用者準備 Rush checkout。所有 git 呼叫都在不讀取系統與使用者設定、不執行 hook 與 fsmonitor 的環境下進行。

1. 讀取 `rush.pair`。若版本 ≥ 0.7.0，確認 `tag` 等於 `v<Rusterm 版本>`。
2. 取得快取的 Lock：`~/Library/Caches/rusterm/rush/.lock` 這個檔案由 macOS 的 `lockf` 持有，防止兩個安裝同時使用快取。另一個安裝仍在執行時等待，超過時間就停止並說明。程序結束或當機時系統會自動釋放，不會留下過期的 Lock；這個檔案保留，不會被刪除。
3. 在 `~/Library/Caches/rusterm/rush/rush.git` 保存 bare repository，裡面只有 git 物件。每次執行都重寫它的設定。`commit` 缺少時才抓取，抓取後向遠端查詢 `tag` 指向的 commit（以 commit 比對，不比對標籤物件）。不一致就拒絕。
4. 每次安裝都在 `~/Library/Caches/rusterm/rush/work/` 底下的 `.new.*` 暫存資料夾建立新的工作目錄：從 bare repository 複製（不借用硬連結），再 checkout 記錄的完整 commit，確認 HEAD 相同，且沒有任何已修改、未追蹤或被忽略的檔案。全部通過後才改名為 `work/rush`，所以中斷的安裝不會留下 `work/rush`；上次中斷留下的 `.new.*` 會在拿到 Lock 後清除。上一次建立的 `work/rush` 會先被移除；由 rusterm 以外建立的目錄會被拒絕。
5. 工作目錄的上層不可有 `.cargo/config.toml` 或 `.cargo/config`，否則停止（使用者自己的 `~/.cargo` 不在此限）。
6. 用 `cargo build --locked` 建置，安裝前再以 `rush --version --json` 核對版本、commit、乾淨狀態與通訊協定版本。

鎖在整個編譯期間都持有，第二個安裝等 60 秒（`RUSTERM_RUSH_LOCK_WAIT`）後會停止並說明。cargo 編譯仍使用使用者自己的環境變數和 `~/.cargo/config.toml`。

以上任一步失敗時，腳本在替換任何執行檔之前停止，並印出原因。已經抓取並核對過的 commit 不需要網路，直接使用；若網路不通又沒有已核對的 commit，安裝停止。

用 `./scripts/bundle-app.sh --prepare-rush` 只執行第 1 至 4 步並印出資料夾路徑，不建置。

Rush 也在 app 內（`Contents/Helpers/rush`，見 [bundled-rush.md](bundled-rush.md)）。`--app-only`、`--preview` 與 `--stage-dir` 都會建置並核對配對的 Rush 放進 app，只是不安裝 `~/.local/bin/rush`；這時也需要 Rush 的原始碼（快取中已有核對過的 commit 時不需要網路）。

開發用的覆寫仍然有效，輸出會說明配對已被覆寫：

- `RUSH_DIR=<路徑>`：改用指定的 Rush checkout。不指定 `RUSH_SHA` 時，預期 commit 為該 checkout 的 HEAD，且不檢查標籤。
- `RUSH_SHA=<commit>`：改抓取指定的 commit，不檢查標籤。
- `RUSH_REMOTE=<網址或路徑>`：改用其他遠端（測試用）。
- `RUSTERM_RUSH_CACHE=<目錄>`：改用其他快取目錄（測試用）。

    bash scripts/bundle-app.sh
    rusterm --version --json
    rush --version --json

確認 expected_rush_sha 與 Rush git_sha 相同。expected_rush_tag 去掉開頭的 `v` 後，與 Rush 的 version 相同。App Settings 顯示執行檔及 daemon 版本。星號表示工作區有修改。若出現「Restart required · rustermd」，舊的服務無法協調更新。待所有 PTY 工作結束後，依原本的服務管理流程更新 rustermd。只重開 GUI 可能會連回原本的服務。

## 首次從舊版升級

先安排安靜時段並暫停提交新工作，特別是 GitHub、GitLab 與雲端 API 請求。舊協定無法列出處理中的 HTTP 工作。以下步驟限原本使用舊版 Hangar 預設 runtime 的使用者。

1. 執行 `python3 scripts/rush-migrate.py`。工具透過本機 socket 檢查 daemon PID、Gate、session 與呼叫數，連續 10 秒無變動才保存私有備份。忙碌時稍後重試。
2. 用 `ps -p <PID> -o command` 確認回報的 PID 是該 runtime 的 Rush daemon。確認沒有執行中的工作後，由管理者手動對這個程序送 SIGTERM。保留舊版 Hangar 的 `hangard` 與所有 PTY。工具本身不會傳送 signal。
3. 執行 `python3 scripts/rush-migrate.py --start`。工具確認舊鎖已釋放、最終快照符合備份，然後啟動新版並核對匯入結果。若快照已改變，保留原始備份，人工核對最終 stats.json 後再決定如何匯入。
4. 以 `rush stats --dir /tmp/hangar-rush-$(id -u) --json` 核對 legacy、state_ok、Gate 上限及累計值。歷史查詢從新版初次啟動開始。

以上步驟只處理舊版 Hangar 在 `/tmp` 啟動的 daemon。現在的 Rusterm 在 `~/Library/Application Support/rusterm/rush` 啟動自己的 daemon，不會匯入這裡保存的計數（見 [rush-runtime.md](rush-runtime.md)）。

## 從 0.9.1 或更早的 daemon 第一次切換

交接由執行中的舊 daemon 決定能不能開始，新版改不了它。分頁裡常有長時間執行的命令，0.9.1 與更早的 daemon 因此可能一直不交接；「全部停止並離開」也不會結束它（#406）。略過下面的步驟沒有壞處：舊 daemon 照常工作，只是沒有換版。原理見 Rush 的 [docs/daemon.md](https://github.com/chrischeng-c4/rush/blob/v0.9.2/docs/daemon.md#the-first-switch-from-091-or-older)。

1. 按 ⌘Q，選「全部停止並離開」。**先不要再開啟 Rusterm。**
2. 在其他終端（例如「終端機」）貼上下面的指令。家目錄路徑太長時，只有 `daemon.pid` 與 `--dir` 在 `$HOME/.rusterm/rush`：這時只把 `D` 改成它。`bin/current/rush` 仍在 Application Support 下面，所以 `R` 不改。

```sh
R="$HOME/Library/Application Support/rusterm/rush"
D="$R"
P="$(cat "$D/daemon.pid")"
ps -ww -p "$P" -o command=
"$R/bin/current/rush" stats --dir "$D" --json | grep -oE '"(daemon_pid|gate_active|gate_queued|http_pending)": *[0-9]+'
ps -ax -o command= | grep '[g]sutil cat'
```

3. 只有在以下都成立時繼續：`ps` 顯示的是 `rush --daemon … --dir <上面的資料夾>`；`daemon_pid` 等於該程序；`gate_active`、`gate_queued`、`http_pending` 都是 0；最後一個指令沒有印出 rush 的 `gsutil cat`。
4. 送 SIGTERM（不要用 `-9`），再開啟 Rusterm：

```sh
kill "$P"
```

舊 daemon 不記下執行中的命令；之後的交接會保留它們。

## 後續自動更新

RushBridge 每 30 秒比對已安裝版本、發行清單與 daemon。Rush 沒有及時回答版本時，保留原本的升級狀態，2 秒後再問，之後間隔加倍，最長 30 秒。還沒有狀態，或連續約 30 秒都沒有回答時，顯示 Unavailable。Update pending 表示舊 daemon 回答忙碌、正在交接，或上次交接太晚、稍後再試。忙碌的意思依執行中的 daemon 版本而定：0.9.2 起只有 Gate 正在使用或有人排隊，以及等待回覆的 HTTP 請求；執行中的命令不算，會交給新 daemon。0.9.1 與更早的版本要等連續 10 秒沒有任何命令（見[從 0.9.1 或更早的 daemon 第一次切換](#從-091-或更早的-daemon-第一次切換)）。若缺少相符的 rush.previous、協定或 schema 不相容，顯示 Restart required。候選程序通過版本與 checkpoint 驗證後才接受工作。失敗時啟動上一版 daemon，安裝的 client 保留新版，面板顯示 Mismatch。太晚不是失敗，見[太晚與失敗](#太晚與失敗)。執行中的 daemon 狀態正常且就是要用的 commit 時，升級狀態一律是 Synced。App Settings 開啟時也會問新分頁使用的 Rush 是哪一版。daemon 已有升級狀態，而這個 Rush 已知不是配對的 commit 時，顯示 Mismatch。還在詢問，或問了兩次都沒有及時回答時，顯示上述已知的升級狀態（#338）。查看 runtime 內的 upgrade-error 記錄。排除問題後重新部署新的 SHA，保留錯誤記錄供追查。

遙測面板只在開啟時查詢歷史，預設最近 30 個 UTC 分鐘，每 10 秒更新。亮色標示升級，陰影標示缺口。Gate 和 session 為即時值，命令形式為累計值。較舊的 daemon 只提供累計統計。

### 太晚與失敗

交接由持有 Rush bridge 的程序執行，也就是 `rustermd`。一次輪詢最多處理約 5 秒，沒完成就由下一次輪詢（0.5 秒後）接著做。

| 步驟 | 太晚時 | 失敗時 | 面板 | `rustermd` 在這時結束或當機 |
|---|---|---|---|---|
| 1. 請舊 daemon 準備 | 沒有回答：請它取消，30 秒後再試 | 忙碌不算失敗 | Update pending | 舊 daemon 10 秒後自己恢復 |
| 2. 請舊 daemon 停止 | 沒有回答：請它取消。它答應取消，就會繼續服務；否則當成正在停止，進入步驟 3，每次輪詢再問 | 無 | Update pending | 同步驟 1 或 3 |
| 3. 等舊程序結束 | 不啟動任何 daemon，也不計次數，每次輪詢再看。結束後若程式約 5 秒內都沒有回答版本、已換成別的 commit，或無法啟動，就不判定它，直接進入步驟 5 | 無 | Update pending，30 秒後 Unavailable | 沒有 daemon，直到下一個 `rustermd` 直接啟動新版，與重開機後相同 |
| 4. 等新 daemon 就緒 | 啟動後 10 秒仍未就緒、自己以 exit 0 結束，或被外來的 signal 結束（例如 Mac 關機時的 TERM、KILL）。從未送出 `activate`，或 `activate` 被拒絕時，停止它並進入步驟 5。`activate` 送出後沒有回答時，它可能已在工作，**不停止它**，每次輪詢再問，直到它啟用或結束 | 其他 exit code、當機的 signal（ABRT、SEGV、BUS、ILL、TRAP、FPE、SYS），或回答了但狀態、commit 不對（之後不論怎麼結束都算）：進入步驟 5 | Update pending，30 秒後 Unavailable | 它 10 秒後自己結束，或已啟用並繼續服務 |
| 5. 舊版重新啟動 | 不停止它，每次輪詢再看 | 它結束：由例行檢查直接啟動新版 | Unavailable；舊版回答後，太晚顯示 Update pending，失敗顯示 Mismatch | 舊版繼續啟動 |

- 舊 daemon 以**程序已結束**為準，不看 `daemon.pid`：Rush 先刪除這個檔案，之後才放開 `daemon.lock` 與 `state/state.lock`。它的 pid 可能已被別的程式重用，所以 `daemon.lock` 連續 1 秒沒有人持有，也算結束；這個檔案不在時無法判斷，就繼續等。
- 任何時候都不會有兩個 daemon 服務同一個資料夾：Rush 以 `daemon.lock` 保證。步驟 3 至 5 若有其他程序在這個資料夾回答，這次交接就結束，不判定成敗；步驟 4 已判定的失敗仍然算數。
- **太晚之後**：從那次嘗試結束算起，1 分鐘後再試，再來 10 分鐘，之後每小時一次，直到成功或 `rustermd` 結束。每次仍要舊 daemon 答應（忙碌的意思見上文）。太晚不寫 `upgrade-error`，只在 stderr 留一行。
- **失敗之後**：同一個 commit 不再嘗試，`rustermd` 重新啟動後也一樣。`upgrade-error` 的格式是 `Failed <新版>, rollback <舊版>, restored=<true|false>, reason=<原因>`。
- **沒有 `reason` 的舊記錄不算數**：0.8.1 與更早的版本把太晚也寫成失敗，檔案看不出差別。新版會再試一次；Rush 若真的壞了，這次會寫下原因，之後不再嘗試。

交接期間沒有人等待它。`rustermd` 只記下「正在交接」，例行檢查看到這個標記就只修 shim，不啟動 daemon。開新分頁、狀態查詢都不受影響。停止 `rustermd` 時最多等目前這一次輪詢，並停止還不可能啟用的新 daemon。這時開的分頁與 daemon 不在時相同：重型指令最多等 6 秒，之後不佔名額直接執行。舊 daemon 若卡在步驟 3 而 socket 還在，重型指令會一直等它；這是 Rush 原有的行為，與以前相同。

交接與遙測對 Rush daemon 的請求，每次讀寫最多等 0.5 秒。這個上限不能拿掉：macOS 不一定會告訴 client 對端已經關閉，daemon 在問題送出的當下結束時，client 可能一直等到逾時（#280）。狀態詢問不改變任何東西，沒有回答就再問一次；測試把其他請求的上限放寬時，狀態詢問最多仍只等 5 秒。`prepare_upgrade`、`shutdown_for_upgrade`、`activate` 不會只因為沒有回答就盲目重送：它可能已經做了，第二次會遇到另一種狀態的 daemon。`activate` 只在之後的狀態仍顯示 candidate 時才再送。

已知限制：

- **更新 App 後，仍在執行的舊 `rustermd` 用舊的規則交接**（各步驟 5 秒，太晚就寫成失敗）。新規則從新版 `rustermd` 第一次啟動起生效，那時沒有 `reason` 的記錄會再試一次。
- 永遠卡住的 daemon 會一直佔著 `daemon.lock`，其他 daemon 無法接手。新的 daemon 也一樣：它收到 `activate` 後沒有回答，又永遠卡住時，因為可能已在工作，所以不會被停止，`rustermd` 結束時也不會。在它的程序結束前沒有 daemon 服務。
- 每次嘗試都會讓閒置的舊 daemon 重新啟動一次，太晚的那幾次也是。Rush 只放在記憶體裡的內容會不見，例如各 session 的項目與 debug 開關。
- 新的 Rush 因為機器的問題而以 exit 1 結束時（例如讀不到要還原的狀態），無法與 Rush 本身的錯誤分辨，仍算失敗。
- 例行檢查不看 `upgrade-error`：已記為失敗的 Rush，在沒有任何 daemon 時仍會被直接啟動。
