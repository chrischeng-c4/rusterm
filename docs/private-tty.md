# Private TTY 分頁

> This doc has moved to [security.md](security.md#3-private-tty-isolation).

`rusterm tty -- PROGRAM [ARGS...]` 在一個暫時的前景分頁執行需要終端的指令（例如登入），等它結束，只回傳結束狀態。

- 分頁不進儲存的版面、重啟還原和復原清單，Auto-Ask 固定關閉。
- 控制介面只能用 `tab.status` 指名它；讀畫面、傳訊息、送輸入、`tab.close`、`tab.focus`、`tab.move` 都會被拒絕。要取消就在視窗關掉分頁，或結束 `rusterm tty` 程序。
- 關閉分頁算取消（130）。啟動或連線錯誤是 125；中斷的連線不重試。
- 沿用呼叫端分頁的 Profile 和登入方式。

完整行為見 [control-plane.md](control-plane.md)。
