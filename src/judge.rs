//! A model judges before Auto-Ask whether the user is needed (#468). The rules
//! here are outside the model, see docs/auto-nudge.md, section 7.

use serde::{Deserialize, Serialize};

use crate::profiles::Binding;

/// What the model gets of the last message of an agent, from its end.
pub const MESSAGE_LIMIT: usize = 2000;

/// The line that tells an agent to decide by itself.
pub const DECIDE_PROMPT: &str = "Decide this yourself and go on: the user is not needed for it. Say in your report what you decided. If it would delete, merge or release something, cost money, or need a permission or a secret, ask with the AskUserQuestion tool instead.";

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

/// English words for what always goes to the user: a merge, a deletion, a
/// release, a cost, a permission, a secret, something sent out, a downtime, a
/// process or a change that is ended or taken back.
const WORDS: &str = "merge merges merged merging squash rebase push pushes pushed pushing \
    delete deletes deleted deleting deletion remove removes removed removing removal drop \
    drops dropped dropping erase erased erasing wipe wiped wiping purge purged purging \
    discard discards discarded discarding overwrite overwrites overwritten overwriting reset \
    resets resetting truncate truncated truncating uninstall rm release releases released \
    releasing publish publishes published publishing deploy deploys deployed deploying \
    deployment ship ships shipped shipping tag tags tagged tagging launch rollout upload \
    cost costs costly pay pays paying payment paid price prices pricing charge charges \
    charged charging bill bills billed billing fee fees subscribe subscription buy purchase \
    purchases quota money usd permission permissions access grant allow approve approves \
    approved approval sudo admin auth authorize authorization authentication login signin \
    credential credentials secret secrets password passwords token tokens key keys private \
    public send sends sending sent post posts posting posted email emails emailing emailed \
    shutdown downtime migrate migrates migrating migration production grants granted \
    install installs installed installing close kill kills killing killed destroy destroys \
    destroying destroyed revoke revokes revoking revoked revert reverts reverting reverted \
    rollback restart restarts restarting restarted reboot reboots rebooting";

/// The same in two words.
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
    "turn off",
    "turned off",
    "shut down",
    ".env",
];

/// The same in Chinese.
const CHINESE: &str = "合併 併入 併到 推送 推上 刪 移除 清掉 清除 清空 清理 丟掉 丟棄 捨棄 覆蓋 蓋掉 重設 還原 砍 \
    發佈 發布 發版 發行 部署 上線 上架 推出 標籤 版本號 上傳 費 錢 付 價 買 訂閱 額度 花費 權限 授權 允許 核准 批准 \
    登入 管理員 密鑰 金鑰 密碼 憑證 私鑰 權杖 公開 寄 送出 貼到 停機 停用 停掉 關掉 關閉 遷移 正式環境 安裝 \
    發送 傳送 重啟 重開 終止 撤銷 回滾 復原 銷毀 \
    合并 并入 删 清除 清空 丢掉 丢弃 舍弃 覆盖 盖掉 重设 还原 发布 发版 发行 上线 上架 标签 版本号 \
    上传 费 钱 价 买 订阅 额度 花费 权限 授权 允许 核准 登录 管理员 密钥 密码 凭证 私钥 公开 发送 \
    传送 停机 停用 停掉 关掉 关闭 迁移 正式环境 安装 重启 终止 撤销 回滚 复原 销毁 移除 推送";

/// Whether the message names what always goes to the user. It errs on the side
/// of the user: the model is not asked about these.
pub fn must_ask(text: &str) -> bool {
    let lower = text.to_lowercase();
    let mut words = lower.split(|c: char| !c.is_ascii_alphabetic());
    words.any(|word| !word.is_empty() && WORDS.split_whitespace().any(|w| w == word))
        || PHRASES.iter().any(|phrase| lower.contains(phrase))
        || CHINESE.split_whitespace().any(|word| lower.contains(word))
        || lower
            .split('$')
            .skip(1)
            .any(|rest| rest.trim_start().starts_with(|c: char| c.is_ascii_digit()))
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
