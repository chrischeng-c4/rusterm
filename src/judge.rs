//! A model judges before Auto-Ask whether the user is needed (#468). The rules
//! here are outside the model, see docs/auto-nudge.md, section 7.

use std::sync::atomic::AtomicBool;

use serde::{Deserialize, Serialize};

use crate::profiles::Binding;

/// What the model gets of the last message of an agent, from its end.
pub const MESSAGE_LIMIT: usize = 2000;

/// The line that tells an agent to decide by itself.
pub const DECIDE_PROMPT: &str = "Decide this yourself and go on, but only if what you decide can be undone and is part of your task. Say in your report what you decided. This gives you no new permission: to delete, merge, release or publish anything, to send anything to somebody, to spend money, to change access, rights or secrets, or to touch production, stop and ask the user with the AskUserQuestion tool. Do the same when you are not sure.";

/// Who judges whether the user is needed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JudgeChoice {
    #[default]
    Rules,
    Haiku,
}

/// What happens when the agent can decide alone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WhenAlone {
    #[default]
    Decide,
    Leave,
}

/// The two App settings of the judge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JudgeSettings {
    #[serde(default)]
    pub judge: JudgeChoice,
    #[serde(default)]
    pub alone: WhenAlone,
}

impl JudgeSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// The three results.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Needed,
    Alone,
    NoQuestion,
}

/// Why there is no result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JudgeFailure {
    /// No answer in time.
    Timeout,
    /// The login has ended, or there is none.
    SignedOut,
    /// Any other error, or an answer outside the three words.
    Failed,
    /// Two calls run already. No notice.
    Busy,
    /// The settings may send Claude Code elsewhere. No call and no notice:
    /// the settings row says it.
    Gateway,
}

/// The interface of every judge.
pub trait Judge: Send + Sync {
    /// Sorts `message` with the login of `binding`.
    fn judge(&self, message: &str, binding: &Binding) -> Result<Verdict, JudgeFailure>;

    /// [`Self::judge`], given up as soon as `cancel` is set.
    fn judge_until(
        &self,
        message: &str,
        binding: &Binding,
        _cancel: &AtomicBool,
    ) -> Result<Verdict, JudgeFailure> {
        self.judge(message, binding)
    }
}

/// What the notice in the tab is about. It travels as the reason of a fired
/// nudge, so a window and a `rustermd` of different versions still agree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    Nudged,
    Decided { question: String },
    Failed(JudgeFailure),
}

const DECIDED: &str = "judge_decided:";
const FAILED: &str = "judge_failed:";

impl Notice {
    pub fn reason(&self) -> String {
        match self {
            Self::Nudged => "judge_needed".into(),
            Self::Decided { question } => format!("{DECIDED}{question}"),
            Self::Failed(why) => {
                let why = match why {
                    JudgeFailure::Timeout => "timeout",
                    JudgeFailure::SignedOut => "signed_out",
                    JudgeFailure::Failed | JudgeFailure::Busy | JudgeFailure::Gateway => "failed",
                };
                format!("{FAILED}{why}")
            }
        }
    }

    pub fn of(reason: &str) -> Self {
        if let Some(question) = reason.strip_prefix(DECIDED) {
            return Self::Decided {
                question: question.into(),
            };
        }
        match reason.strip_prefix(FAILED) {
            Some("timeout") => Self::Failed(JudgeFailure::Timeout),
            Some("signed_out") => Self::Failed(JudgeFailure::SignedOut),
            Some(_) => Self::Failed(JudgeFailure::Failed),
            None => Self::Nudged,
        }
    }
}

/// Words that wait for the user, without a question mark.
const WAITS: &[&str] = &[
    "請回",
    "請選擇",
    "請告訴我",
    "请回",
    "请选择",
    "请告诉我",
    "let me know which",
    "wait for your",
    "say the word",
    "please choose",
    "please select",
];

/// Whether the rules see a sign of a question. Without one nothing is sent.
pub fn has_sign(text: &str) -> bool {
    let lower = text.to_lowercase();
    text.contains(['?', '？']) || WAITS.iter().any(|words| lower.contains(words))
}

// Two lists, as the two mistakes cost differently.
//
// The wide one stands against "decide it yourself": a wrong hit only shows a
// question to the user. By kind: removing or replacing, merging and publishing,
// sending to somebody outside, money, access and rights and secrets, switching
// a service off, history. A list never ends: the line that tells an agent to
// decide says the same itself.
//
// The narrow one, [`must_show`], stands against "no question": there a wrong
// hit turns a report into a nudge.

/// English words.
const WORDS: &str = "\
    delete deletes deleted deleting deletion remove removes removed removing removal drop \
    drops dropped dropping erase erased erasing wipe wiped wiping purge purged purging \
    discard discards discarded discarding reset resets resetting truncate truncated truncating \
    uninstall rm nuke nukes nuked nuking shred trash unlink prune prunes pruned pruning \
    cleanup destroy destroys destroyed destroying decommission terminate terminates terminated \
    kill kills killing killed \
    overwrite overwrites overwritten overwriting replace replaces replaced replacing amend \
    revert reverts reverting reverted rollback \
    merge merges merged merging squash rebase push pushes pushed pushing release releases \
    released releasing publish publishes published publishing unpublish deploy deploys deployed \
    deploying deployment ship ships shipped shipping tag tags tagged tagging launch rollout \
    upload announce announces announced broadcast \
    send sends sending sent post posts posting posted email emails emailing emailed share shares \
    shared sharing notify notifies notified customer customers vendor vendors \
    cost costs costly pay pays paying payment paid price prices pricing charge charges charged \
    charging bill bills billed billing fee fees subscribe subscription buy purchase purchases \
    quota money usd dollar dollars euro euros yen monthly yearly annually invoice invoices \
    refund refunds \
    permission permissions access grant grants granted allow approve approves approved approval \
    sudo admin auth authorize authorization authentication login signin credential credentials \
    secret secrets password passwords token tokens key keys private public chmod chown firewall \
    expose exposes exposed invite invites revoke revokes revoking revoked \
    shutdown downtime disable disables disabled disabling restart restarts restarting restarted \
    reboot reboots rebooting migrate migrates migrating migration production install installs \
    installed installing close rmdir cancel cancels cancelled canceled cancelling force forces \
    forced forcing lawyer lawyers";

/// The same in more than one word.
const PHRASES: &[&str] = &[
    "force-push",
    "clean up",
    "cleans up",
    "cleaned up",
    "cleaning up",
    "roll out",
    "rolled out",
    "log in",
    "sign in",
    "shut down",
    ".env",
    "a month",
    "per month",
    "a year",
    "per year",
    "per seat",
    "credit card",
    "third party",
    "third-party",
    "upgrade the plan",
    "paid plan",
    "open source",
    "go live",
    "goes live",
    "to the internet",
    "to the public",
    "to everyone",
    "rewrite the history",
    "rewrite history",
    "rewrite the git history",
    "filter-branch",
    "filter-repo",
    "format the disk",
    "format the drive",
    "format the volume",
    "stop the server",
    "stop the service",
    "stop production",
    "on main",
    "to main",
    "into main",
    "get rid of",
    "reply to",
    "respond to",
];

/// Verbs that switch a thing off together with a word after them, also with the
/// name of the thing in between: "turn it off", "take the old site down".
const PAIRS: &[(&[&str], &[&str])] = &[
    (&["turn", "turns", "turned", "turning"], &["off"]),
    (&["switch", "switches", "switched", "switching"], &["off"]),
    (
        &["shut", "shuts", "shutting", "power", "powering"],
        &["off", "down"],
    ),
    (
        &["stop", "stops", "stopped", "stopping"],
        &[
            "server",
            "service",
            "database",
            "db",
            "cluster",
            "instance",
            "daemon",
            "production",
        ],
    ),
    (
        &["take", "takes", "took", "taken", "taking", "bring", "tear"],
        &["down", "offline"],
    ),
];

/// How many words can stand between the two words of a pair.
const BETWEEN: usize = 3;

/// In Chinese, traditional.
const CHINESE: &str = "\
    刪 移除 移掉 拿掉 清掉 清除 清空 清理 清光 丟掉 丟棄 捨棄 抹掉 抹除 格式化 歸零 作廢 銷毀 銷燬 汰除 \
    解除安裝 卸載 砍 覆蓋 覆寫 蓋掉 取代 替換 換掉 重設 還原 復原 回滾 撤銷 終止 \
    合併 併入 併到 推送 推上 發佈 發布 發版 發行 釋出 部署 上線 上架 推出 標籤 版本號 上傳 公告 公開 刊登 張貼 開源 \
    寄 送出 貼到 發送 傳送 傳給 分享給 通知 回信 回覆客戶 給客戶 廠商 對外 \
    費 錢 付 價 買 訂閱 訂購 下單 扣款 刷卡 帳單 退款 匯款 轉帳 儲值 加購 續約 解約 退訂 額度 花費 美元 歐元 日圓 台幣 \
    塊錢 每月 每年 月費 年費 升級方案 \
    權限 授權 允許 核准 批准 登入 管理員 密鑰 金鑰 密碼 憑證 私鑰 權杖 開放 防火牆 連接埠 白名單 帳號 停權 \
    停機 停用 停掉 停服 停止服務 暫停服務 中斷服務 下線 下架 關機 關站 關掉 關閉 重啟 重開 遷移 正式環境 安裝 \
    改寫歷史 重寫歷史 改歷史 扔掉 清一清 發信 代您 代你 簽署 簽約 簽合約 正式站 提交";

/// The same, simplified.
const SIMPLIFIED: &str = "\
    删 移除 清除 清空 丢掉 丢弃 舍弃 抹掉 抹除 格式化 归零 作废 销毁 卸载 覆盖 覆写 盖掉 取代 替换 换掉 重设 还原 复原 回滚 \
    撤销 终止 合并 并入 推送 发布 发版 发行 释出 部署 上线 上架 标签 版本号 上传 公告 公开 刊登 张贴 开源 \
    发送 传送 传给 分享给 通知 回信 回复客户 给客户 厂商 对外 \
    费 钱 价 买 订阅 订购 下单 扣款 刷卡 账单 帐单 退款 汇款 转账 充值 续约 解约 退订 额度 花费 美元 欧元 日元 台币 \
    块钱 每月 每年 月费 年费 升级方案 \
    权限 授权 允许 核准 登录 管理员 密钥 密码 凭证 私钥 开放 防火墙 端口 白名单 账号 停权 \
    停机 停用 停掉 停服 停止服务 暂停服务 中断服务 下线 下架 关机 关站 关掉 关闭 重启 迁移 正式环境 安装 \
    改写历史 重写历史 改历史 扔掉 清一清 发信 代您 代你 签署 签约 签合同 正式站 提交";

/// Whether an amount of money stands in the text: a currency sign beside a
/// number, or a number with a Chinese unit.
fn has_money(lower: &str) -> bool {
    let signs = ['$', '€', '£', '¥', '₩', '₹'];
    let chars: Vec<char> = lower.chars().filter(|c| *c != ' ').collect();
    chars.windows(2).any(|pair| {
        signs.contains(&pair[0]) && pair[1].is_ascii_digit()
            || pair[0].is_ascii_digit() && signs.contains(&pair[1])
            || pair[0].is_ascii_digit() && matches!(pair[1], '元' | '塊' | '块')
    })
}

/// Whether two words of a pair stand near each other.
fn has_pair(words: &[&str]) -> bool {
    words.iter().enumerate().any(|(at, verb)| {
        let after = words.iter().skip(at + 1).take(BETWEEN + 1);
        PAIRS.iter().any(|(verbs, ends)| {
            verbs.contains(verb) && after.clone().any(|word| ends.contains(word))
        })
    })
}

/// Whether the message names what always goes to the user. It errs on the side
/// of the user: the model does not decide about these.
pub fn must_ask(text: &str) -> bool {
    let lower = text.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphabetic())
        .filter(|word| !word.is_empty())
        .collect();
    words
        .iter()
        .any(|word| WORDS.split_whitespace().any(|w| w == *word))
        || has_pair(&words)
        || PHRASES.iter().any(|phrase| lower.contains(phrase))
        || CHINESE
            .split_whitespace()
            .chain(SIMPLIFIED.split_whitespace())
            .any(|word| lower.contains(word))
        || has_money(&lower)
        // The widest mode of a file.
        || lower.contains("777")
}

/// The narrow list: words that show a question also when the model reads none.
const SHOWN_WORDS: &str = "merge merges merged merging delete deletes deleted deleting deletion \
    release releases released releasing permission permissions";

const SHOWN_PHRASES: &[&str] = &[
    "force push",
    "force-push",
    "合併",
    "合并",
    "併入",
    "并入",
    "刪",
    "删",
    "發佈",
    "發布",
    "發版",
    "发布",
    "发版",
    "權限",
    "权限",
    "強制推送",
    "强制推送",
    "強推",
    "强推",
];

/// Paying, which counts together with an amount.
const PAYS: &[&str] = &["pay ", "pays ", "paying ", "payment", "付", "扣款", "刷卡"];

/// Whether the message is shown to the user also when the model reads no
/// question in it: a merge, a deletion, a release, a payment of an amount, a
/// permission or a force push.
pub fn must_show(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower
        .split(|c: char| !c.is_ascii_alphabetic())
        .any(|word| SHOWN_WORDS.split_whitespace().any(|w| w == word))
        || SHOWN_PHRASES.iter().any(|phrase| lower.contains(phrase))
        || has_money(&lower) && PAYS.iter().any(|word| lower.contains(word))
}

/// The end of the message, at most [`MESSAGE_LIMIT`] characters.
pub fn cut(text: &str) -> &str {
    match text.char_indices().rev().nth(MESSAGE_LIMIT - 1) {
        Some((start, _)) => &text[start..],
        None => text,
    }
}

/// How long the question of a notice is at most.
const SHOWN: usize = 80;

/// The last question of the message, short enough for a notice.
pub fn short_question(text: &str) -> String {
    let mut sentences = Vec::new();
    for line in text.lines() {
        let mut start = 0;
        let mut chars = line.char_indices().peekable();
        while let Some((at, c)) = chars.next() {
            let spaced = chars.peek().is_none_or(|(_, next)| *next == ' ');
            if matches!(c, '。' | '！' | '？') || matches!(c, '.' | '!' | '?') && spaced {
                let end = at + c.len_utf8();
                sentences.push(&line[start..end]);
                start = end;
            }
        }
        sentences.push(&line[start..]);
    }
    let sentences: Vec<String> = sentences
        .iter()
        .map(|sentence| {
            let plain: String = sentence.chars().filter(|c| !"*`".contains(*c)).collect();
            let plain = plain.trim().trim_start_matches(['-', '#', '>', ' ']);
            plain.to_owned()
        })
        .filter(|sentence| !sentence.is_empty())
        .collect();
    let question = sentences.iter().rev().find(|s| s.ends_with(['?', '？']));
    let Some(found) = question.or(sentences.last()) else {
        return String::new();
    };
    if found.chars().count() <= SHOWN {
        return found.clone();
    }
    found.chars().take(SHOWN - 1).chain(['…']).collect()
}
