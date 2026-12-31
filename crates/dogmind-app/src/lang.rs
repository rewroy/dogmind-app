//! The words of the interface. English is written in the code and is the key; what another language shows is in a table here,
//! and a word it does not have shows in English. `{0}` and so on stand for values, in whatever order the language wants them.

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use dogmind_agent::{conversation_key, images, llm};

static JAPANESE: AtomicBool = AtomicBool::new(false);

/// `system`, `en` or `ja`.
pub fn set(choice: &str) {
    JAPANESE.store(resolves_to_japanese(choice, system_is_japanese()), Ordering::Relaxed);
}

pub fn is_japanese() -> bool {
    JAPANESE.load(Ordering::Relaxed)
}

fn resolves_to_japanese(choice: &str, system: bool) -> bool {
    match choice {
        "ja" => true,
        "en" => false,
        _ => system,
    }
}

pub fn system_is_japanese() -> bool {
    unsafe { windows_sys::Win32::Globalization::GetUserDefaultUILanguage() & 0x3FF == 0x11 }
}

fn japanese() -> &'static HashMap<&'static str, &'static str> {
    static TABLE: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    TABLE.get_or_init(|| JA.iter().copied().collect())
}

#[cfg(test)]
pub fn has_japanese(english: &str) -> bool {
    japanese().contains_key(english)
}

/// These words in the language of the interface.
pub fn t(english: &str) -> &str {
    if is_japanese() {
        japanese().get(english).copied().unwrap_or(english)
    } else {
        english
    }
}

/// The result shown for a tool in both session views. Older records can carry a nonzero exit alongside an ok outcome.
pub fn tool_outcome_words(outcome: &str, failed_exit: bool) -> String {
    match outcome {
        "ok" if failed_exit => t("Failed").to_string(),
        "ok" => t("Done").to_string(),
        "failed" | "error" => t("Failed").to_string(),
        "timeout" => t("Timed out").to_string(),
        "declined_person" => t("You declined").to_string(),
        "refused_gate" => t("Blocked by Dogmind").to_string(),
        "refused_no_change" => t("Changes disabled for this turn").to_string(),
        "cancelled" => t("Stopped").to_string(),
        other => other.replace('_', " "),
    }
}

/// How a model request ended, as shown in both the trajectory and the timeline.
pub fn request_end_words(end: &str) -> String {
    match end {
        "stop" => t("It finished").into(),
        "tool_calls" => t("It asked for calls").into(),
        "length" => t("It ran out of room and was cut off").into(),
        "cancelled_person" => t("You stopped it").into(),
        "stopped_app:draft_stop" => t("Stopped a draft that went on too long").into(),
        "stopped_app:warm_up" => t("Warm-up finished").into(),
        other => match other.split_once(':') {
            Some(("error", kind)) => {
                let reason = match kind {
                    "unfinished" => t("the answer did not finish"),
                    "transient" => t("the connection broke"),
                    "overflow" => t("the conversation is too long"),
                    "rejected" => t("the server refused the request"),
                    "down" => t("the server could not be reached"),
                    "no_vision" => t("the model cannot read pictures"),
                    _ => kind,
                };
                tf("It failed: {0}", &[&reason])
            }
            Some(("stopped_app", why)) => tf("Dogmind stopped it: {0}", &[&why]),
            _ => other.to_string(),
        },
    }
}

/// The same, with values for `{0}`, `{1}`...
pub fn tf(english: &str, values: &[&dyn Display]) -> String {
    dogmind_agent::fill_template(t(english), values)
}

/// A reason on an approval card, which the gate gives in English as a template with what varies in it (a path, a word, a number), joined by "; " where there are several. The same
/// words in the person's language where the app has them (`dogmind_agent::safety::REASONS`), with what varies put back in.
pub fn reason(text: &str) -> String {
    reason_in(text, is_japanese())
}

fn reason_in(text: &str, japanese: bool) -> String {
    if !japanese {
        return text.to_string();
    }
    text.split("; ").map(reason_part).collect::<Vec<String>>().join("; ")
}

fn reason_part(part: &str) -> String {
    for template in dogmind_agent::safety::REASONS {
        let Some(found) = fill_of(template, part) else { continue };
        if let Some(words) = japanese().get(template) {
            return dogmind_agent::fill_template(words, &found);
        }
    }
    part.to_string()
}

/// What stands in the places of `{0}`, `{1}`... of a template in a text that is made from it; none if it is not.
fn fill_of(template: &str, text: &str) -> Option<Vec<String>> {
    let mut found: Vec<String> = Vec::new();
    let (mut rest, mut left) = (text, template);
    while let Some(at) = left.find('{') {
        let literal = &left[..at];
        rest = rest.strip_prefix(literal)?;
        let close = left[at..].find('}')? + at;
        left = &left[close + 1..];
        // (what stands there runs up to the literal that follows it, and to the end if none does)
        let next = left.find('{').map_or(left, |next| &left[..next]);
        let value = if next.is_empty() { rest } else { &rest[..rest.find(next)?] };
        found.push(value.to_string());
        rest = &rest[value.len()..];
    }
    (rest == left).then_some(found)
}

/// What the agent says of itself comes as English, some of it with a detail after the words that are always the same. Under one of its sentences there may be a line the server said: that
/// stays as it came, in English, on a line of its own.
pub fn notice(text: &str) -> String {
    notice_in(text, is_japanese())
}

fn notice_in(text: &str, japanese: bool) -> String {
    let (sentence, said) = llm::split(text);
    let words = if japanese { without_system_code(&in_japanese(sentence)) } else { without_system_code(sentence) };
    match said {
        Some(said) => format!("{words}\n{said}"),
        None => words,
    }
}

/// Why a turn failed, in two parts: the app's sentence in the person's language, and where the server said anything, its line (in English as it came) with the words that tell whose it is.
/// `embedded`: it was the engine this app starts, and writing brings it back.
pub fn failure_parts(text: &str, embedded: bool) -> (String, Option<String>) {
    failure_parts_in(text, embedded, is_japanese())
}

fn failure_parts_in(text: &str, embedded: bool, japanese: bool) -> (String, Option<String>) {
    let text = if embedded { llm::for_the_engine(text) } else { text.to_string() };
    let (sentence, said) = llm::split(&text);
    (notice_in(sentence, japanese), said.map(|said| said_by_in(embedded, said, japanese)))
}

/// A line a server said, with the words in front of it that tell whose it is: the engine this app starts, or a server.
pub fn said_by(embedded: bool, said: &str) -> String {
    said_by_in(embedded, said, is_japanese())
}

fn said_by_in(embedded: bool, said: &str, japanese: bool) -> String {
    let label = if embedded { "The engine said: " } else { "The server said: " };
    let label = if japanese { self::japanese().get(label).copied().unwrap_or(label) } else { label };
    format!("{label}{said}")
}

fn in_japanese(text: &str) -> String {
    if let Some(words) = japanese().get(text) {
        return (*words).to_string();
    }
    for (english, words) in NOTICES {
        if let Some(rest) = text.strip_prefix(english) {
            return format!("{words}{rest}");
        }
    }
    for (english, words) in COUNTED {
        let (before, after) = english.split_once("{0}").unwrap_or((english, ""));
        if let Some(count) = text.strip_prefix(before).and_then(|rest| rest.strip_suffix(after)) {
            return words.replace("{0}", count);
        }
    }
    text.to_string()
}

/// Windows' words for a failure are in the person's language; the number after them, ` (os error 10061)`, helps no one.
fn without_system_code(text: &str) -> String {
    let mut out = text.to_string();
    while let Some(at) = out.find(" (os error ") {
        let Some(end) = out[at..].find(')') else { break };
        out.replace_range(at..at + end + 1, "");
    }
    out
}

const NOTICES: &[(&str, &str)] = &[
    ("reads a place secrets are kept: ", "秘密が置かれた場所を読みます: "),
    (llm::SERVER_ERROR, "サーバーでエラーが起きました。会話はそのまま残っています。もう一度送ってください。サーバーからの内容: "),
    (llm::REFUSED, "サーバーがこの依頼を受け付けませんでした。会話はそのまま残っています。サーバーからの内容: "),
    (llm::NO_ANSWER, "サーバーから応答がありません。起動しているか、アドレスが正しいかを確認してください: "),
    ("the session could not be saved: ", "セッションを保存できませんでした: "),
    (dogmind_agent::session::DAMAGE_NOTICE, "この会話の読み取れない行を省いて開きました: 行 "),
    ("this turn cannot be rewound: ", "このターンは巻き戻せません: "),
    ("a rewind will not bring this edit back: ", "この編集は巻き戻しでは戻せません: "),
    ("the rule could not be saved, so it lasts this session: ", "ルールを保存できなかったため、このセッションの間だけ有効です: "),
    ("Claude declined this request (", "Claude がこの依頼を断りました ("),
    ("Claude: ", "Claude からのエラー: "),
    ("the Codex app-server asked for something this transport does not allow: ", "Codex が、この接続では許可されない操作を求めました: "),
    ("the Codex app-server tried to use a tool of its own: ", "Codex が独自のツールを使おうとしました: "),
    ("codex: ", "Codex を実行できませんでした: "),
    ("codex ", "Codex のエラー: "),
];

/// What holds a number at its front or in its middle.
const COUNTED: &[(&str, &str)] = &[
    ("Session compacted: old tool outputs shortened by {0} KB", "セッションを圧縮しました: 古いツール出力を {0} KB 短くしました"),
    ("Session compacted: every tool output, the newest too, shortened by {0} KB, as nothing else would fit", "セッションを圧縮しました: ほかに減らせるものがないため、最新のものも含めてツール出力を {0} KB 短くしました"),
    ("{0} tool calls failed in this turn: stopped so that you can look", "このターンでツール呼び出しが {0} 回失敗したため、確認できるように止めました。"),
    ("the model made the same call {0} times with nothing edited in between: stopped so that you can look", "モデルが何も編集せずに同じ呼び出しを {0} 回繰り返したため、確認できるように止めました。"),
    ("stopped after {0} iterations", "{0} 回繰り返したところで止めました。もう一度送ると続けられます。"),
];

const JA: &[(&str, &str)] = &[
    ("Let's go", "行こう"),
    // Background work, and the notices that wake a session.
    ("Wake later", "あとで再開"),
    ("woken by background work", "バックグラウンドの作業で再開"),
    ("Notice", "通知"),
    ("A background command ended", "バックグラウンドのコマンドが終わりました"),
    ("A background command printed the line it was watched for", "バックグラウンドのコマンドが待っていた行を出力しました"),
    ("A wait is up", "待機時間になりました"),
    ("Exit code {0}  ·  ran {1}", "終了コード {0}  ·  実行時間 {1}"),
    ("Timed out  ·  ran {0}", "時間切れ  ·  実行時間 {0}"),
    ("Cancelled  ·  ran {0}", "中止  ·  実行時間 {0}"),
    ("Did not run", "実行されませんでした"),
    ("Ended  ·  ran {0}", "終了  ·  実行時間 {0}"),
    ("Running for {0}, and going on", "{0} 実行中で、そのまま続いています"),
    ("Set for {0}", "{0} の待機"),
    ("{0} min {1} s", "{0} 分 {1} 秒"),
    ("{0} h {1} min", "{0} 時間 {1} 分"),
    ("In the background", "バックグラウンド"),
    ("waits for {0}", "{0} を待っています"),
    ("ended", "終了"),
    ("in {0}", "あと {0}"),
    ("Stop all", "すべて止める"),
    ("It goes on with what waits in the background, and says here when it has something for you. Quit it from the tray icon's menu to end all of it.", "バックグラウンドで待っているものは続きます。用があるときはここで通知します。すべて終えるには、トレイのアイコンのメニューから終了してください。"),
    ("Standing by", "待機中"),
    (dogmind_agent::background::PAUSED_IN_A_ROW, "自動の再開を止めました。このセッションは、あなたの言葉なしに 30 回続けて自分で動き出しました。メッセージを書くと続きます。"),
    (dogmind_agent::background::PAUSED_IN_AN_HOUR, "自動の再開を止めました。このセッションは、この 1 時間に 60 回自分で動き出しました。1 時間たつと続きます。"),
    (dogmind_agent::background::SERVER_WAIT_NOTE, "サーバーが戻るのを待っています。戻ったら、止まったターンを続けます"),
    (dogmind_agent::background::SERVER_WAIT_SET, "サーバーが応答しません。戻ったら、Dogmind がこのターンを自動で続けます(15 秒ごとに確認し、最長 60 分)。Stop、待っているものの一覧、またはメッセージを書くと、待つのをやめます。"),
    ("The server is back", "サーバーが戻りました"),
    ("Away for {0} after the turn failed", "ターンの失敗から {0} 後"),
    // Commands.
    ("Go through the first setup again", "最初のセットアップをやり直す"),
    ("How to use this app", "このアプリの使い方"),
    ("Version, model, folder and connection", "バージョン、モデル、フォルダー、接続状態"),
    ("A new session in this folder", "このフォルダーで新しいセッションを始める"),
    ("The same as /new", "/new と同じ"),
    ("Open another session of this folder", "このフォルダーの別のセッションを開く"),
    ("Find in this conversation: /find words", "この会話の中を検索: /find 語句"),
    ("Search all sessions: /search words", "全セッションを検索: /search 語句"),
    ("Name this session", "このセッションに名前を付ける"),
    ("Sum up the conversation to make room", "会話を要約して空きを作る"),
    ("Ask the last request again", "最後の依頼をもう一度送る"),
    ("Edit and resend the last sent message", "最後に送ったメッセージを編集して再送"),
    ("Edit and resend", "編集して再送"),
    ("Edit and resend (restore files)", "ファイルを戻して編集・再送"),
    ("That message can no longer be edited and resent.", "そのメッセージはもう編集・再送できません。"),
    ("Revert hunk", "この変更を戻す"),
    ("Revert this hunk", "この変更ブロックを戻す"),
    ("Could not revert this change: {0}", "この変更を戻せませんでした: {0}"),
    ("Binary files cannot be reverted hunk by hunk.", "バイナリファイルはハンク単位では戻せません。"),
    ("That change block is no longer present.", "その変更ブロックはもう存在しません。"),
    ("Reverting a newly created file is not supported hunk by hunk.", "新規作成ファイルのハンク単位の差し戻しには対応していません。"),
    ("The file has changed since this diff was loaded; reload /diff and try again.", "差分を読み込んだ後にファイルが変更されました。/diff を開き直してからやり直してください。"),
    ("... and {0} more lines", "... 残り {0} 行"),
    ("Go back to an earlier turn: its files, the conversation, or both", "前のターンに戻る: ファイル、会話、またはその両方"),
    ("Copy the last answer", "最後の回答をコピー"),
    ("What changed in the folder, file by file", "フォルダーの変更をファイルごとに見る"),
    ("Tokens and speed of this session", "このセッションのトークン数と速度"),
    ("Where this session's time went: each turn's requests and tools", "このセッションの時間の使われ方: ターンごとのリクエストとツール"),
    ("The trajectory cannot be read: {0}", "経過の記録を読めません: {0}"),
    ("This session has no trajectory yet: it is written as the session runs.", "このセッションにはまだ経過の記録がありません。セッションが進むと書かれます。"),
    ("Have the model write this project's DOGMIND.md", "このプロジェクトの DOGMIND.md をモデルに書かせる"),
    ("Change how the model runs: /model Claude", "接続先を変更: /model Claude"),
    ("How hard to think: none low medium high xhigh/max default", "思考の強さ: none low medium high xhigh/max default"),
    ("When to ask: ask edits auto plan", "確認のタイミング: ask edits auto plan"),
    ("Look and plan first, and change nothing until you say", "まず調査して計画し、指示があるまで何も変更しない"),
    ("The skills of this folder, from Claude's and Codex's folders too", "このフォルダーのスキル (Claude と Codex のフォルダーも含む)"),
    ("What is kept between sessions", "セッションをまたいで保持される内容"),
    ("MCP server status, /mcp candidates, /mcp import [NAME]", "MCP の状態を表示。取り込み候補は /mcp candidates、取り込みは /mcp import [名前]"),
    ("What may always run in this folder", "このフォルダーで常に実行してよいもの"),
    ("Show or hide the thinking", "思考の表示を切り替える"),
    ("Open another program's folder on PATH to sandboxed commands, with one Windows prompt", "PATH にある別のプログラムのフォルダーをサンドボックス内のコマンドに開く (Windows の確認が 1 回出ます)"),
    ("Look into", "調査"),
    ("Run a program", "プログラムを実行"),
    ("From a program: {0}", "プログラムから: {0}"),
    ("Code Mode", "コードモード"),
    ("Lets the model run a short program that calls several tools at once.", "モデルが短いプログラムを実行し、複数のツールをまとめて呼び出せます。"),
    ("Check a page", "ページを確認"),
    ("How the agent should talk and work, for every new session", "エージェントの話し方と進め方 (新しいセッションすべてに適用)"),
    ("Open Straydog's dashboard beside the conversation", "Straydog のダッシュボードを会話の横に開く"),
    ("Open a web address beside the conversation, as a dashboard or a server you run", "Web のアドレスを会話の横に開く (ダッシュボードや、自分で動かしているサーバーなど)"),
    ("Show or hide the panel on the right", "右パネルの表示を切り替える"),
    ("Show a web page or picture of the folder beside the conversation", "フォルダーの Web ページや画像を会話の横に表示する"),
    ("As Windows is set, dark, or light: the next of them", "Windows の設定、ダーク、ライトを順に切り替える"),
    ("Allow safe commands without asking, or not", "安全なコマンドを確認なしで実行するかを切り替える"),
    ("Start a session in another folder", "別のフォルダーでセッションを始める"),
    ("Settings: models and connections", "設定: モデルと接続先"),
    ("Settings: models on this PC", "設定: この PC のモデル"),
    ("Settings: general", "設定: 全般"),
    ("Open the engine's log", "エンジンのログを開く"),
    ("Close the app", "アプリを閉じる"),
    // Choices of the composer.
    ("Default", "既定"),
    ("None", "なし"),
    ("Low", "低"),
    ("Medium", "中"),
    ("High", "高"),
    ("Extra high", "最高"),
    ("Max", "最大"),
    ("Ask first", "毎回確認"),
    ("Accept edits", "編集を許可"),
    ("Auto", "自動"),
    ("Plan first", "計画のみ"),
    ("Effort: {0}", "思考: {0}"),
    ("Connections...", "接続先..."),
    ("Allow safe commands without asking", "安全なコマンドは確認なしで実行"),
    ("Show the thinking", "思考を表示"),
    // The transcript.
    ("This has text that reads like instructions to an AI. It went to the model marked as data, with word not to act on it.\n", "AI への指示のように読める文章が含まれています。データとして印を付け、従わないよう伝えた上でモデルに渡しました。\n"),
    ("… {0} lines above", "… 上に {0} 行"),
    ("… {0} more lines", "… 残り {0} 行"),
    ("loading", "読み込み中"),
    ("starting the engine", "エンジンを起動中"),
    ("waiting for the last engine to end", "前のエンジンの終了を待っています"),
    ("authenticate", "モデルを確認中"),
    ("drafter", "ドラフターを確認中"),
    ("prepare", "モデルを配置中"),
    ("load", "モデルを読み込み中"),
    ("warm", "GPU を準備中"),
    ("vram", "GPU メモリの空きを待っています"),
    ("The settings could not be saved: {0}\n", "設定を保存できませんでした: {0}\n"),
    ("Thinking…", "考え中…"),
    ("Compacting the session…", "セッションを圧縮しています…"),
    ("Retrying the request…", "応答をやり直しています…"),
    ("Reading the conversation: {0} of {1} tokens ({2}%)", "会話を読み込み中: {1} token のうち {0}({2}%)"),
    (dogmind_agent::safety::REASON_OFF_THIS_PC, "このパスは、このPCの外にある別のマシンやデバイスにつながっています。開くと、あなたのサインイン情報をそこに渡すことになります: {0}"),
    (dogmind_agent::safety::REASON_SECRET_READ, "秘密が置かれた場所を読みます: {0}"),
    (dogmind_agent::safety::REASON_RUNS_OFF_THIS_PC, "このPCの外の場所で実行します: {0}"),
    (dogmind_agent::safety::REASON_PLANTED, "このフォルダーの {1} が、インストール済みのプログラムではなく `{0}` として実行されます"),
    (dogmind_agent::safety::REASON_NETWORK, "このコマンドはネットワークを使います"),
    (dogmind_agent::safety::REASON_OUTSIDE_AND_OFF_THIS_PC, "ワークスペースの外で、このPCの外でもあります: {0}"),
    (dogmind_agent::safety::REASON_OUTSIDE, "ワークスペースの外です: {0}"),
    (dogmind_agent::safety::REASON_GIT_FOLDER, "Git 自身のフォルダーの中です: {0}"),
    (dogmind_agent::safety::REASON_LONG_QUERY, "検索語が長すぎます（{0} 文字）。このPCのテキストが外に出てしまいます"),
    (dogmind_agent::safety::REASON_WEB_NOTE, "この会話にはウェブの内容が含まれていて、メモはこの先のすべてのセッションに残ります"),
    (dogmind_agent::safety::REASON_WEB_FORGET, "この会話にはウェブの内容が含まれていて、メモを消すとこの先のすべてのセッションが変わります"),
    (dogmind_agent::safety::REASON_WEB_ASKED, "この会話にはウェブの内容が含まれていて、これはそこから求められたことかもしれません"),
    (dogmind_agent::safety::REASON_CARGO_OUTSIDE, "このワークスペースはサンドボックスの中の cargo では読めないため、サンドボックスの読み込みの制限を外して実行します。あなたが読めるファイルはすべて読め、ネットワークも止められません"),
    (dogmind_agent::safety::REASON_TOO_LARGE_TO_KEEP, "このファイルは 256 MB より大きいため、巻き戻し用のコピーを取りません。書き換えたり消したりすると元に戻せません: {0}"),
    (dogmind_agent::safety::REASON_CARGO_CONFIG_RUNS, "ここの cargo の設定は {0} も実行し、同じ範囲に届きます"),
    (dogmind_agent::safety::REASON_OUTSIDE_SANDBOX, "サンドボックスの外で、あなたとして実行します。あなたが読み書きできるファイルはすべて読み書きでき、ネットワークにも届きます"),
    (dogmind_agent::safety::REASON_UNTRUSTED_MCP, "この MCP サーバーはまだ信頼されていません。応答は信頼できないデータとして扱われます"),
    ("Needs tools this app does not have: mcp__{0}__…", "このアプリにないツールが必要です: mcp__{0}__…"),
    ("Needs something of another app that this app does not have: {0}", "このアプリにない、別のアプリの機能が必要です: {0}"),
    ("a connector of another app", "別のアプリのコネクター"),
    ("subagents that it spawns", "自分で起動するサブエージェント"),
    ("another app's scheduled tasks", "別のアプリの定期タスク"),
    ("Waiting for the server to restart…", "サーバーの再起動を待っています…"),
    ("Waiting for the server: {0}", "サーバーを待っています: {0}"),
    ("Writing…", "書いています…"),
    ("Waiting for a response…", "応答を待っています…"),
    ("Waiting for the engine…", "エンジンの起動を待っています…"),
    ("{0} s", "{0} 秒"),
    ("{0} so far", "{0} 件目"),
    ("Don't ask for safe commands", "安全なコマンドは確認なしで実行"),
    ("Give the variable's name below.", "下に変数の名前を入力してください。"),
    ("System", "システム"),
    ("The longest conversation is a number of tokens, or leave it empty.", "会話の長さの上限はトークン数で入力するか、空欄にしてください。"),
    ("On this PC (Straydog)", "この PC で動かす (Straydog)"),
    ("Another computer or an online service", "別のコンピューターやオンラインサービス"),
    ("ChatGPT plan (Codex)", "ChatGPT のプラン (Codex)"),
    ("Claude (API key)", "Claude (API キー)"),
    ("An address looks like http://192.168.1.20:8080/v1", "アドレスは http://192.168.1.20:8080/v1 のような形です"),
    ("An address looks like https://api.anthropic.com/v1, or leave it empty.", "アドレスは https://api.anthropic.com/v1 のような形です。空欄でもかまいません。"),
    ("Claude needs an API key: paste it here.", "Claude には API キーが必要です。ここに貼り付けてください。"),
    ("The key could not be removed from Windows Credential Manager, so it is still kept there: {0}", "キーを Windows の資格情報マネージャーから削除できませんでした。まだそこに保存されています: {0}"),
    ("The API key of {0} could not be kept in Windows Credential Manager ({1}), and it is no longer in the settings file. Paste it again in Settings, under its connection.", "{0} の API キーを Windows の資格情報マネージャーに保存できず、設定ファイルにも残っていません。設定のその接続で、もう一度貼り付けてください。（{1}）"),
    ("the web search", "Web 検索"),
    ("That looks like a key, and a name is written in the settings file and in messages. Give the connection a name of your own, and paste the key in the API key field.", "キーのように見えます。名前は設定ファイルやメッセージに書かれます。接続には別の名前を付けて、キーは API キーの欄に貼り付けてください。"),
    ("An address may not hold a key (user:password@ or ?key=): it is written in the settings file and in messages. Paste the key in the API key field, and leave it out of the address.", "アドレスにキーを含めることはできません（user:password@ や ?key= など）。アドレスは設定ファイルやメッセージに書かれます。キーは API キーの欄に貼り付け、アドレスからは外してください。"),
    ("That is not the name of an environment variable. A key itself goes in the API key field above.", "環境変数の名前ではないようです。キーそのものは上の API キーの欄に貼り付けてください。"),
    ("{0}: the saved API key is gone. Paste it again in Settings.", "{0}: 保存した API キーが見つかりません。設定でもう一度貼り付けてください。"),
    ("The graphics memory limit is a number of GB, or leave it empty.", "グラフィックメモリの上限は GB の数字で入力するか、空欄にしてください。"),
    ("Models and connections", "モデルと接続先"),
    ("Read again from the start: {1} s ({0} tokens{2})", "最初から再読み込みで {1} 秒 ({0} token{2})"),
    ("Last read took {1} s ({0} tokens{2})", "前の読み込みに {1} 秒 ({0} token{2})"),
    (", {0} GB from the drive", "・ドライブから {0} GB"),
    ("Permissions and safety", "権限と安全"),
    ("Tools", "ツール"),
    ("First setup", "はじめの設定"),
    ("Run again", "もう一度行う"),
    ("Read pictures", "画像を読む"),
    ("Read pictures ({0})", "画像を読む ({0})"),
    ("Its file: {0}", "そのファイル: {0}"),
    ("{0} to download in all", "ダウンロードは合計 {0}"),
    ("Get it too", "一緒に取得する"),
    ("That can be done once the work under way has ended.", "今の作業が終わるとできるようになります。"),
    ("Setting up the vision file...", "画像用ファイルを準備しています..."),
    ("Getting the faster-writing data...", "高速化データを取得しています..."),
    ("The model is set up, without the faster-writing data: choosing it in Settings > Models on this PC gets it.", "モデルのセットアップは完了しました。高速化データは取得していません。設定の「この PC のモデル」で選ぶと取得します。"),
    ("The model is set up, but its faster-writing data did not come ({0}). Choosing it in Settings > Models on this PC tries again.", "モデルのセットアップは完了しましたが、高速化データを取得できませんでした ({0})。設定の「この PC のモデル」で選ぶと、もう一度取得します。"),
    ("The faster-writing data is off. Its file stays in {0}, and choosing it again needs no download.", "高速化データをオフにしました。ファイルは {0} に残っているので、もう一度選んでもダウンロードは要りません。"),
    ("The faster-writing data is not in {0}.", "高速化データが {0} にありません。"),
    ("No model is set up here.", "ここにはモデルが設定されていません。"),
    ("The faster-writing data is ready. The engine restarts when the work under way ends.", "高速化データの準備ができました。今の作業が終わると、エンジンを再起動します。"),
    ("This model can't read pictures.", "このモデルは画像を読めません。"),
    ("This model's vision file did not load. Its log says why: /log", "このモデルの画像用ファイルを読み込めませんでした。理由はログにあります: /log"),
    ("Fetching the vision file.", "画像用ファイルを取得しています。"),
    ("Reading pictures takes a file of {0} that this model does not have yet.", "画像を読むには、このモデルにまだない {0} のファイルが必要です。"),
    ("Reading pictures is turned off.", "画像の読み取りはオフになっています。"),
    ("Turn on", "オンにする"),
    ("Download", "ダウンロード"),
    ("About", "このアプリについて"),
    ("Which versions these are", "バージョンを確認する"),
    ("Straydog: reading...", "Straydog: 読み取り中..."),
    ("Straydog: not found", "Straydog: 見つかりません"),
    ("Straydog: no version given", "Straydog: バージョン不明"),
    ("Waiting", "確認待ち"),
    ("Error", "エラー"),
    ("after this work", "この作業のあとで"),
    ("when connected", "接続できたら"),
    ("when the engine is ready", "エンジンの準備ができたら"),
    ("at its next step", "次のステップの前に"),
    ("Send it into this work now", "今の作業に割り込んで送る"),
    ("Not recommended: it needs {0} of graphics memory free, and this PC has {1} for it", "非推奨: グラフィックスメモリの空きが {0} 必要で、この PC で使えるのは {1}"),
    ("This Straydog does not set up a model that it finds too big for this PC. A newer Straydog does.", "この Straydog は、この PC には大きすぎると判断したモデルを設定しません。新しい Straydog なら設定できます。"),
    ("Branch from here: a new session with the conversation up to this answer", "ここから分岐: この回答までの会話で新しいセッションを始めます"),
    ("This answer is not in the saved session yet, so there is nothing to branch from. Try again once it is.", "この回答はまだセッションに保存されていないため、分岐できません。保存されてからもう一度試してください。"),
    ("That part of the conversation was compacted, so there is nothing to branch from.", "その部分の会話は圧縮済みのため、分岐できません。"),
    ("{0} (branch)", "{0} (分岐)"),
    ("Try again", "再試行"),
    ("Remove remaining session files", "会話の残りのファイルを削除"),
    ("The conversation was deleted. Some files remain: {0}", "会話を削除しました。次のファイルが残っています。{0}"),
    ("A conversation now exists at this location. Its files were kept.", "同じ場所に会話があるため、会話と関連ファイルを保持しました。"),
    ("The deletion could not be completed: {0}", "会話の削除を完了できませんでした。{0}"),
    ("The session could not be renamed: {0}", "会話の名前を保存できませんでした。{0}"),
    ("The branch could not be made: {0}", "分岐を作れませんでした: {0}"),
    ("Discard", "破棄"),
    ("Optional. Kept in Credential Manager", "任意。資格情報マネージャーに保存"),
    ("Anything with an OpenAI-compatible API", "OpenAI 互換の API があるもの"),
    ("Previous change (P)", "前の変更 (P)"),
    ("Next change (N)", "次の変更 (N)"),
    ("Pinned", "ピン留め"),
    ("Pin", "ピン留め"),
    ("Unpin", "ピン留めを外す"),
    ("Pin this session to the top of the sidebar, or unpin it", "このセッションをサイドバーの上にピン留め、または解除"),
    ("Trust what it returns", "返す内容を信頼する"),
    ("Describe tools", "ツールの説明を取得"),
    ("What a trusted server returns no longer makes later commands ask. Its own tools still ask.", "信頼したサーバーの返す内容を理由に、以後のコマンドが確認することはなくなります。サーバー自身のツールは引き続き確認します。"),
    ("What this server returns no longer counts as web content, so later commands stop asking on its account. Its tools still ask, and in a session that already has web content they keep asking. What it returns is still marked as data.", "このサーバーの返す内容は Web の内容として扱われなくなり、それを理由に以後のコマンドが確認することはなくなります。ツール自体は引き続き確認し、すでに Web の内容がある会話では確認を続けます。返す内容は引き続きデータとして扱います。"),
    ("Needs an NVIDIA GPU. Downloads a model of about 75 GB", "NVIDIA の GPU が必要です。約 75 GB のモデルをダウンロードします"),
    ("Needs an NVIDIA GPU. Downloads the Straydog engine (about 0.6 GB) and a model of about 75 GB", "NVIDIA の GPU が必要です。Straydog のエンジン(約 0.6 GB)と約 75 GB のモデルをダウンロードします"),
    ("Fetching the Straydog engine from GitHub...", "GitHub から Straydog のエンジンを取得しています..."),
    ("Fetching the Straydog engine: {0} of {1}", "Straydog のエンジンを取得しています: {1} のうち {0}"),
    ("Needs the Codex program from OpenAI, which is not on this PC", "OpenAI の Codex プログラムが必要ですが、この PC にはありません"),
    ("A key from console.anthropic.com, paid by use", "console.anthropic.com で発行するキー (従量課金)"),
    ("A key comes from console.anthropic.com, under API keys, and is paid by use: a Claude plan does not include it.", "キーは console.anthropic.com の API keys で発行します。従量課金で、Claude のプランには含まれません。"),
    ("Cannot run here: this PC has no NVIDIA GPU", "この PC では動かせません: NVIDIA の GPU がありません"),
    ("Cannot run here yet: the NVIDIA driver needs updating", "まだ動かせません: NVIDIA ドライバーの更新が必要です"),
    ("No NVIDIA driver was found on this PC. To run a model on this PC you need an NVIDIA GPU and a driver that supports CUDA 13. Another computer or an online service can be used too.", "この PC で NVIDIA のドライバーが見つかりません。この PC でモデルを動かすには、NVIDIA の GPU と、CUDA 13 に対応したドライバーが必要です。別のコンピューターやオンラインのサービスも使えます。"),
    ("The NVIDIA driver is too old (it supports CUDA up to {0}), so this PC cannot run the model. Update the NVIDIA driver to the latest version and try again (a version that supports CUDA 13 is needed).", "NVIDIA のドライバーが古いため(CUDA {0} まで対応)、この PC ではモデルを動かせません。NVIDIA のドライバーを最新版に更新してから、もう一度お試しください(CUDA 13 に対応した版が必要です)。"),
    ("Cannot run here: this GPU is too old", "動かせません: この GPU は古すぎます"),
    ("Straydog runs on an NVIDIA GeForce RTX 20 series or newer, and this PC's GPU is older. You can still use a model on another computer, an online service, Codex or Claude.", "Straydog は NVIDIA GeForce RTX 20 シリーズ以降で動きます。この PC の GPU はそれより古いものです。別のコンピューターのモデル、オンラインサービス、Codex、Claude は使えます。"),
    ("Cannot run here: too little graphics memory", "この PC では動かせません: グラフィックスメモリが足りません"),
    ("Straydog cannot start on this PC", "この PC では Straydog を起動できません"),
    ("Started from inside the zip: extract it first", "zip の中から起動されています: 先に展開してください"),
    ("straydog.exe is not beside this app", "このアプリの隣に straydog.exe がありません"),
    ("Straydog needs an NVIDIA GPU with its driver, and this PC has none (an AMD or Intel GPU does not work). You can still use a model on another computer, an online service, Codex or Claude.", "Straydog には NVIDIA の GPU とそのドライバーが必要ですが、この PC にはありません (AMD や Intel の GPU では動きません)。別のコンピューターやオンラインサービス、Codex、Claude のモデルなら使えます。"),
    ("CUDA cannot use this PC's NVIDIA GPU: {0}. Install the newest driver from nvidia.com and try again, or use a model on another computer, an online service, Codex or Claude.", "CUDA がこの PC の NVIDIA GPU を使えません: {0}。nvidia.com から最新のドライバーを入れてもう一度試すか、別のコンピューターやオンラインサービス、Codex、Claude のモデルを使ってください。"),
    ("These models need {0} of graphics memory, and this PC's GPU has {1}. You can still use a model on another computer, an online service, Codex or Claude.", "これらのモデルには {0} のグラフィックスメモリが必要ですが、この PC の GPU は {1} です。別のコンピューターやオンラインサービス、Codex、Claude のモデルなら使えます。"),
    ("it finds no GPU", "GPU が見つかりません"),
    ("{0} of memory", "メモリ {0}"),
    ("{0} of memory, {1} free now", "メモリ {0} (いまの空き {1})"),
    ("{0} to download, {1} on the drive", "ダウンロード {0} / 保存 {1}"),
    ("{0} to download", "ダウンロード {0}"),
    ("{0} GB free on that drive", "そのドライブの空き {0} GB"),
    ("Runs on the graphics card alone: fastest", "GPU だけで動作: 最速"),
    ("Part of it waits in memory: a little slower", "一部はメモリ上: 少し遅い"),
    ("Part of it is read from the drive: slower", "一部はドライブから: 遅い"),
    ("A library Straydog needs is missing from its folder (cublas64_13.dll, cublasLt64_13.dll). Extract the whole zip again, and keep its files together.", "Straydog に必要なライブラリがフォルダーにありません (cublas64_13.dll、cublasLt64_13.dll)。zip 全体を展開し直し、ファイルをまとめて置いてください。"),
    ("A library beside Straydog is damaged or from another version. Extract the whole zip again, over the old folder.", "Straydog の隣のライブラリが壊れているか、別のバージョンです。zip 全体を古いフォルダーに上書きで展開し直してください。"),
    ("Windows refused to run straydog.exe (access denied). An antivirus or a policy on this PC may be blocking it.", "Windows が straydog.exe の実行を拒否しました (アクセス拒否)。ウイルス対策ソフトか、この PC のポリシーが止めている可能性があります。"),
    ("Windows refused to run {0}. Smart App Control, an antivirus or a policy on this PC may be blocking it: this app is not signed yet.", "Windows が {0} の実行を拒否しました。スマート アプリ コントロール、ウイルス対策ソフト、またはこの PC のポリシーが止めている可能性があります。このアプリはまだ署名されていません。"),
    ("This program was started from inside its zip file. Extract the whole zip to a folder, and start it there.", "zip ファイルの中から起動されています。zip 全体をフォルダーに展開し、そこから起動してください。"),
    ("straydog.exe was not found beside this app. Keep all the files of the zip together, or choose another way.", "このアプリの隣に straydog.exe が見つかりません。zip のファイルをまとめて置くか、別の方法を選んでください。"),
    ("Downloading {0}", "ダウンロード中 {0}"),
    ("Checking what has arrived of {0}", "受信済みの分を確認中 {0}"),
    ("Checking {0}", "確認中 {0}"),
    ("Preparing {0}", "準備中 {0}"),
    ("Building the faster-writing data {0}", "高速化データを作成中 {0}"),
    ("The download stopped and could not go on: {0}. What has arrived stays in the folder, and downloading again goes on from there.", "ダウンロードが止まり、続けられませんでした: {0}。受信済みの分はフォルダーに残り、もう一度ダウンロードするとその続きから再開します。"),
    ("The connection dropped. Trying again in {0} seconds, from where it stopped ({1} of {2})...", "接続が切れました。{0} 秒後に、止まったところから再開します ({1}/{2})..."),
    ("This model takes {0} GB on its drive, and that drive has {1} GB free. Choose a folder on another drive, or make room.", "このモデルはドライブ上で {0} GB 使いますが、そのドライブの空きは {1} GB です。別のドライブのフォルダーを選ぶか、空きを作ってください。"),
    ("Dogmind needs Windows 11.", "Dogmind には Windows 11 が必要です。"),
    ("This app ended unexpectedly last time. What happened is in {0}. /report writes a report you can send.", "前回、このアプリは予期せず終了しました。内容は {0} にあります。/report で送れるレポートを作成できます。"),
    ("Write a problem report", "問題のレポートを作成"),
    ("Write what can be sent about a problem", "問題について送れる内容を書き出します"),
    ("Written to {0}. Nothing is sent by itself: read it, and send it with what you were doing to whoever you had this app from, in any way you like.", "{0} に書き出しました。自動では送信されません。内容を確認し、何をしていたかを添えて、このアプリを受け取った相手に好きな方法で送ってください。"),
    ("The installer asks this app to close, to replace its files. It is still working, so it stays open: when it is done, quit it from the tray icon and press Try again in the installer.", "インストーラーがファイルを置き換えるため、このアプリを閉じるよう求めています。作業中なので開いたままにしています。終わったらトレイのアイコンから終了し、インストーラーで「もう一度試す」を押してください。"),
    ("It is done. Closing this takes away the program too: {0}", "完了しました。これを閉じるとプログラムも削除されます: {0}"),
    ("{0} of {1} GB in all ({2}%)", "全体で {1} GB 中 {0} GB ({2}%)"),
    ("This model's licence: {0}. Read its terms", "このモデルのライセンス: {0}。条項を読む"),
    ("{0} is on a network drive, and the engine has no network to read a model by. Choose a folder on a drive of this PC.", "{0} はネットワーク ドライブにあります。エンジンはネットワークを使えないため、そこのモデルを読めません。この PC のドライブのフォルダーを選んでください。"),
    ("{0} is on a FAT32 drive, which cannot hold a file of 4 GB or more, and a model's files are far larger. Choose a folder on an NTFS or exFAT drive.", "{0} は FAT32 のドライブにあります。FAT32 は 4 GB 以上のファイルを保存できず、モデルのファイルはそれよりずっと大きいものです。NTFS か exFAT のドライブのフォルダーを選んでください。"),
    ("You cannot write in {0}. Choose a folder of your own.", "{0} には書き込めません。自分のフォルダーを選んでください。"),
    ("{0} belongs to another account, so the engine could not be let read a model there. Choose a folder of your own.", "{0} は別のアカウントのフォルダーのため、エンジンにそこのモデルを読ませることができません。自分のフォルダーを選んでください。"),
    ("{0} is on a network drive. Commands cannot run there, as the sandbox has no network; files can still be read and edited.", "{0} はネットワーク ドライブにあります。サンドボックスはネットワークを使えないため、そこではコマンドを実行できません。ファイルの読み取りと編集はできます。"),
    ("{0} is on a drive with no file permissions ({1}). Commands cannot be contained there, so they do not run; files can still be read and edited.", "{0} はファイルのアクセス許可がないドライブ ({1}) にあります。コマンドを閉じ込められないため、そこでは実行しません。ファイルの読み取りと編集はできます。"),
    ("{0} belongs to another account. Commands need its permissions changed, so they may not run; a folder of your own is safer.", "{0} は別のアカウントのフォルダーです。コマンドの実行にはアクセス許可の変更が必要なため、実行できないことがあります。自分のフォルダーのほうが確実です。"),
    ("{0} is kept by OneDrive or another cloud, with files that may be online only. A command in the sandbox cannot bring those down and sees them as missing, and every build gets synced: a folder outside it works better.", "{0} は OneDrive などのクラウドで管理されていて、オンラインだけにあるファイルがあるかもしれません。サンドボックス内のコマンドはそれらを取得できず、ないものとして扱います。またビルドのたびに同期も走ります。クラウドの外のフォルダーのほうがうまく動きます。"),
    ("Written to {0}. Nothing is sent by itself: read it, and attach it at {1} with what you were doing.", "{0} に書き出しました。自動では送信されません。内容を確認し、何をしていたかを添えて {1} に添付してください。"),
    ("Remove this app from this PC", "この PC からアプリを削除"),
    ("Remove this app from this PC?", "この PC からアプリを削除しますか？"),
    ("Remove...", "削除..."),
    ("Remove all", "すべて削除"),
    ("Remove, keep the model", "削除してモデルは残す"),
    ("Removing...", "削除しています..."),
    ("This takes away what this app has left on this PC: its settings, sessions and logs, the keys it saved in Credential Manager, and what it opened to its sandbox. Your workspaces stay as they are.", "このアプリが PC に残したものを削除します: 設定、セッション、ログ、資格情報マネージャーに保存したキー、サンドボックスに開いた権限。ワークスペースのファイルはそのまま残ります。"),
    ("The downloaded model is not in the app's folder, and stays.", "ダウンロードしたモデルはアプリのフォルダーの外にあるので残ります。"),
    ("The downloaded model is in {0}. It goes too, unless you keep it.", "ダウンロードしたモデルは {0} にあります。残すことを選ばなければ一緒に削除します。"),
    ("It is done. To finish, close this and delete the folder this app runs from: {0}", "完了しました。最後に、これを閉じて、このアプリを実行しているフォルダーを削除してください: {0}"),
    ("The model stays in {0}.", "モデルは {0} に残っています。"),
    ("These could not be removed:", "次のものは削除できませんでした:"),
    ("This app did not make these, so they stay in {0}:", "次のものはこのアプリが作ったものではないため、{0} に残しています:"),
    ("As you write", "入力に合わせる"),
    ("This folder's path is too long for Windows to run a program in it, so commands will not start here. Files can still be read and edited. A folder with a shorter path has neither limit.", "このフォルダーはパスが長すぎて Windows がプログラムを起動できないため、ここではコマンドを実行できません。ファイルの読み書きはできます。パスの短いフォルダーならこの制限はありません。"),
    ("The first it offers", "最初に提供されるもの"),
    ("If it needs one", "必要な場合のみ"),
    ("Kept in Windows Credential Manager", "資格情報マネージャーに保存"),
    ("This cannot be undone. Files in the folder stay.", "元に戻せません。フォルダーのファイルは残ります。"),
    ("Only the agent's own edits come back. What this overwrites is saved first.", "戻せるのはエージェント自身の編集だけです。上書きされる内容は先に保存されます。"),
    ("If you have not signed in yet, run  codex login  in a terminal first.", "まだサインインしていなければ、先にターミナルで  codex login  を実行してください。"),
    ("The Codex program is not on this PC. Install it from OpenAI (github.com/openai/codex), run  codex login  in a terminal, then press Continue.", "Codex のプログラムがこの PC にありません。OpenAI のもの (github.com/openai/codex) をインストールし、ターミナルで  codex login  を実行してから、「続ける」を押してください。"),
    ("Found ANTHROPIC_API_KEY in the environment: leave this empty to use it.", "環境変数に ANTHROPIC_API_KEY があります。使うときは空のままにしてください。"),
    ("Only for a gateway", "ゲートウェイを使うときのみ"),
    ("Automatic", "自動"),
    ("Longest conversation (tokens)", "会話の長さの上限 (トークン)"),
    ("Faster-writing data (5 GB)", "高速化データ (5 GB)"),
    ("Faster-writing data (built in)", "高速化データ (内蔵)"),
    ("Faster-writing data ({0})", "高速化データ ({0})"),
    ("Faster-writing data", "高速化データ"),
    ("DFlash2 (recommended)", "DFlash2 (推奨)"),
    ("DSpark (recommended)", "DSpark (推奨)"),
    ("Faster-writing data ({0}, not used on this PC)", "高速化データ ({0}・この PC では使われていません)"),
    ("Faster-writing data (not used on this PC)", "高速化データ (この PC では使われていません)"),
    ("Brave Search key", "Brave Search のキー"),
    ("No skills yet.", "スキルはまだありません。"),
    ("Theme", "テーマ"),
    ("Text size", "文字の大きさ"),
    ("Small", "小"),
    ("Standard", "標準"),
    ("Large", "大"),
    ("Larger", "特大"),
    ("The conversation, what you type and the page beside it.", "会話、入力欄、横のページの文字が変わります。"),
    ("A skill turned off is neither offered to the model nor started with /name. A session already under way keeps its list, but cannot read one that is off.", "オフにしたスキルはモデルに示されず、/スキル名 でも起動しません。始まっているセッションは一覧をそのまま持ちますが、オフのスキルは読めません。"),
    ("Enabled", "有効"),
    ("Disabled", "無効"),
    ("Memory", "記憶"),
    ("Tasks ({0})", "タスク ({0})"),
    ("What runs by itself: tasks you set, and what goes on in the background", "自動で動くもの: 登録したタスクと、裏で動いているもの"),
    ("A task starts a session by itself when its time comes, while Dogmind is open or in the tray. One missed while it was closed runs once when you open it again.", "時間になると、タスクが自動でセッションを始めます。Dogmind が開いているか、トレイにある間に動きます。閉じている間に過ぎた分は、次に開いたときに 1 回だけ実行します。"),
    ("Add a task", "タスクを追加"),
    ("Edit the task", "タスクを編集"),
    ("Going on in the background", "裏で動いているもの"),
    ("Run now", "今すぐ実行"),
    ("Open the last run", "前回の結果を開く"),
    ("Open the session", "セッションを開く"),
    ("What to do", "やること"),
    ("How often", "繰り返し"),
    ("Date", "日付"),
    ("Day of the week", "曜日"),
    ("Day of the month", "日"),
    ("Time", "時刻"),
    ("Minutes past the hour", "毎時何分"),
    ("Once", "1 回だけ"),
    ("Every hour", "毎時"),
    ("Every day", "毎日"),
    ("Monday to Friday", "平日 (月～金)"),
    ("Every week", "毎週"),
    ("Every month", "毎月"),
    ("Monday", "月曜日"),
    ("Tuesday", "火曜日"),
    ("Wednesday", "水曜日"),
    ("Thursday", "木曜日"),
    ("Friday", "金曜日"),
    ("Saturday", "土曜日"),
    ("Sunday", "日曜日"),
    ("Once, on {0} at {1}", "1 回だけ {0} {1}"),
    ("Every hour, at minute {0}", "毎時 {0} 分"),
    ("Every day at {0}", "毎日 {0}"),
    ("Monday to Friday at {0}", "平日 (月～金) {0}"),
    ("Every {0} at {1}", "毎週{0} {1}"),
    ("Day {0} of every month at {1}", "毎月 {0} 日 {1}"),
    ("next {0}", "次回 {0}"),
    ("Running now", "実行中"),
    ("Starts when the model is connected and no other task is running", "モデルにつながり、ほかのタスクが終わりしだい始まります"),
    ("Has not run yet", "まだ実行していません"),
    ("Last run {0}: done", "前回 {0}: 完了"),
    ("Last run {0}: it stopped with an error", "前回 {0}: エラーで止まりました"),
    ("Last run {0}: stopped before it was done", "前回 {0}: 途中で止まりました"),
    ("Last run {0}: its folder was not there", "前回 {0}: フォルダーが見つかりませんでした"),
    ("This task did not run: its folder {0} is not there.", "このタスクは実行できませんでした: フォルダー {0} がありません。"),
    ("less than a minute", "1 分未満"),
    ("{0} min", "{0} 分"),
    ("running for {0}", "実行中 {0}"),
    ("goes on in {0}", "再開まで {0}"),
    ("It runs in Auto, whatever \"When to ask\" is set to. What Auto still asks about, such as a command that needs the network, waits for you.", "「確認のタイミング」の設定にかかわらず「自動」で実行します。ネットワークを使うコマンドなど、「自動」でも確認するものは、あなたを待ちます。"),
    ("Press again to delete", "もう一度押すと削除"),
    ("There can be {0} tasks. Delete one first.", "タスクは {0} 個までです。先にどれかを削除してください。"),
    ("Write what the task is to do.", "タスクにやらせることを書いてください。"),
    ("That folder is not there.", "そのフォルダーはありません。"),
    ("Write the minutes as a number from 0 to 59.", "分は 0 から 59 の数字で書いてください。"),
    ("Write the time like 9:00 or 21:30.", "時刻は 9:00 や 21:30 のように書いてください。"),
    ("Write the date like 2026-12-31 or 12/31.", "日付は 2026-12-31 や 12/31 のように書いてください。"),
    ("Write the day as a number from 1 to 31.", "日は 1 から 31 の数字で書いてください。"),
    ("That time has already gone by.", "その日時はもう過ぎています。"),
    ("The tasks could not be read, and none is started: {0}", "タスクを読み込めなかったため、どれも実行しません: {0}"),
    ("The tasks could not be saved, and none is started: {0}", "タスクを保存できなかったため、どれも実行しません: {0}"),
    ("A new version is here.", "新しいバージョンがあります。"),
    ("Restart to update", "再起動して更新"),
    ("It restarts into the new version when this work is done.", "この作業が終わったら、再起動して新しいバージョンにします。"),
    ("Not now", "やめる"),
    ("A new version of Dogmind is here", "Dogmind の新しいバージョンがあります"),
    ("Open the app to restart into it.", "アプリを開いて、再起動するか選んでください。"),
    ("This project", "このプロジェクトについて"),
    ("You, in every project", "あなたについて（すべてのプロジェクト）"),
    ("What the model keeps from one session to the next, and a new session reads. Remove what is wrong or should not be kept.", "モデルがセッションをまたいで覚えていることで、新しいセッションが読み込みます。間違っているものや残したくないものは削除してください。"),
    ("That skill is turned off. Settings > Skills turns it on.", "そのスキルはオフになっています。設定 > スキル でオンにできます。"),
    ("Show the model's thinking", "モデルの思考を表示"),
    ("Group tool calls into one line", "ツールの実行を 1 行にまとめる"),
    ("Connections", "接続先"),
    ("Details", "詳細"),
    ("How it runs", "動かし方"),
    ("Address", "アドレス"),
    ("Model", "モデル"),
    ("API key", "API キー"),
    ("Replace", "置き換える"),
    ("chevron-right|Other ways to give the key", "chevron-right|キーのその他の指定方法"),
    ("chevron-down|Other ways to give the key", "chevron-down|キーのその他の指定方法"),
    ("Read from an environment variable", "環境変数から読む"),
    ("Variable name", "変数の名前"),
    ("Read from the variable {0}", "環境変数 {0} から読みます"),
    ("Read from this file: {0}", "このファイルから読みます: {0}"),
    ("The key was removed.", "キーを削除しました。"),
    ("Another connection has that name.", "同じ名前の接続先があります。"),
    ("Connecting.", "接続しています。"),
    ("Connecting again.", "接続し直しています。"),
    ("Choose a model", "モデルを選ぶ"),
    ("Where models are kept", "モデルの保存先"),
    ("Graphics memory limit (GB)", "グラフィックメモリの上限 (GB)"),
    ("Longest conversation", "会話の長さの上限"),
    ("Engine", "エンジン"),
    ("Open the dashboard", "ダッシュボードを開く"),
    ("When to ask", "確認のタイミング"),
    ("Web search and reading", "Web の検索と閲覧"),
    ("MCP servers", "MCP サーバー"),
    ("No server yet.", "サーバーはまだありません。"),
    ("Import from Claude and Codex", "Claude と Codex から取り込む"),
    ("Add a server", "サーバーを追加"),
    ("Change {0}", "{0} を変更"),
    ("Command or URL", "コマンドまたは URL"),
    ("Environment variables", "環境変数"),
    ("Headers", "ヘッダー"),
    ("A line each, as NAME=value.", "1 行に 1 つ、NAME=value の形で書きます。"),
    ("A line each, as Name: value. An Authorization header goes here.", "1 行に 1 つ、Name: value の形で書きます。Authorization ヘッダーもここに書きます。"),
    ("A program, or the URL of a server", "プログラム、またはサーバーの URL"),
    ("Separated by spaces", "スペース区切り"),
    ("{0} tools", "ツール {0} 個"),
    ("1 tool", "ツール 1 個"),
    ("Its app is not connected ({0}). Open the app and turn its connection on.", "操作先のアプリに接続できません({0})。アプリを起動し、接続をオンにしてください。"),
    ("Disconnected. Use /mcp import {0} to reconnect.", "接続が切れました。/mcp import {0} で再接続できます。"),
    ("Did not start: {0}. To retry, open this server in Settings > Tools and choose Save.", "起動できませんでした: {0}。再接続するには、設定の「ツール」でこのサーバーを編集し、「保存」を押してください。"),
    ("{0} did not start: {1}", "{0} を起動できませんでした: {1}"),
    (dogmind_agent::mcp::INVALID_SERVER_URL, "http:// または https:// のサーバー URL を入力してください。ホスト名に空白がないか、ポート番号と IPv6 アドレスの角括弧が正しいかを確認してください。"),
    ("the program is not there, nor in a folder on PATH", "指定の場所にも PATH のフォルダーにもプログラムがありません"),
    ("The list of servers could not be read, and none was started: {0}", "サーバーの一覧を読み込めなかったため、どれも起動していません: {0}"),
    ("Give the server a name.", "サーバーの名前を入力してください。"),
    ("Give a command to run, or the URL of a server.", "実行するコマンドか、サーバーの URL を入力してください。"),
    ("There is a server called {0} already.", "{0} という名前のサーバーはすでにあります。"),
    ("Line {0} of the headers is not Name: value: {1}", "ヘッダーの {0} 行目が Name: value の形になっていません: {1}"),
    ("Line {0} of the variables is not NAME=value: {1}", "環境変数の {0} 行目が NAME=value の形になっていません: {1}"),
    ("{0} was saved. Once it is up, its tools join the conversation from your next message.", "{0} を保存しました。起動が終わると、次のメッセージから会話で使えます。"),
    ("{0} was removed.", "{0} を削除しました。"),
    ("Licenses", "ライセンス"),
    ("LICENSE.txt is not beside this program.", "このプログラムの隣に LICENSE.txt がありません。"),
    ("Check for updates", "更新を確認"),
    ("Checking…", "確認中…"),
    ("Update automatically", "自動で更新する"),
    ("Update bundled Straydog automatically", "同梱 Straydog を自動更新する"),
    ("At startup, Dogmind checks for a newer compatible Straydog and stages it. The running engine is left alone. This does not update an engine you chose yourself.", "起動時に互換性のある新しい Straydog を確認して準備します。実行中のエンジンは変更しません。指定した別のエンジンは更新しません。"),
    ("The newer Straydog could not start. The previous engine is being restored.", "新しい Straydog を起動できなかったため、前のエンジンに戻します。"),
    ("Straydog {0} is ready for the next engine start.", "Straydog {0} を準備しました。次のエンジン起動から使います。"),
    ("Straydog {0} is up to date.", "Straydog {0} は最新です。"),
    ("Downloading Straydog {0}… {1}%", "Straydog {0} をダウンロードしています… {1}%"),
    ("Straydog {0} is ready: it is used after the app restarts.", "Straydog {0} の準備ができました。アプリを再起動すると使います。"),
    ("Straydog is the engine named in the settings ({0}): Dogmind does not update it.", "Straydog は設定で指定したエンジン ({0}) なので、Dogmind からは更新しません。"),
    ("This app has no Straydog engine of its own to update.", "このアプリには、更新する Straydog のエンジンがありません。"),
    ("The version of the Straydog engine in use could not be read.", "使っている Straydog のエンジンの版を読み取れませんでした。"),
    ("Straydog is not updated automatically.", "Straydog は自動では更新しない設定です。"),
    ("The new Straydog model check could not start: {0}", "新しい Straydog のモデル確認を開始できません: {0}"),
    ("The new Straydog model check timed out.", "新しい Straydog のモデル確認が時間内に終わりませんでした。"),
    ("The new Straydog returned an unreadable model check result.", "新しい Straydog のモデル確認結果を読み取れませんでした。"),
    ("The new Straydog does not support model checks, so it was not selected.", "新しい Straydog はモデル確認に対応していないため、選択しませんでした。"),
    ("Model check failed.", "モデル確認に失敗しました。"),
    ("The new Straydog cannot use this model: {0}", "新しい Straydog はこのモデルを使用できません: {0}"),
    ("The model was updated to a new version.", "モデルが新しいバージョンに更新されました。"),
    ("The model was updated to a new version. Open Settings > Models on this PC and click Update.", "モデルが新しいバージョンに更新されました。「設定 > この PC のモデル」から「更新」を押してください。"),
    ("The Straydog update could not be prepared. See engine.log for details.", "Straydog の更新を準備できませんでした。詳細は engine.log を確認してください。"),
    ("The engine update folder cannot be a link.", "エンジンの更新先にリンクは使用できません。"),
    ("The engine update was cancelled.", "エンジンの更新を取り消しました。"),
    ("GitHub could not be reached to fetch the Straydog engine. It is fetched once this PC is online.", "Straydog のエンジンを取得するための GitHub に接続できませんでした。この PC がオンラインになったら取得します。"),
    ("No Straydog release for this PC was found on GitHub.", "この PC で使える Straydog のリリースが GitHub に見つかりませんでした。"),
    ("Straydog {0} failed to start on this PC before, so it was not fetched again.", "Straydog {0} は以前この PC で起動できなかったため、再取得しませんでした。"),
    ("The fetched Straydog engine could not be selected.", "取得した Straydog のエンジンを選択できませんでした。"),
    ("SHA256SUMS does not list the standalone engine.", "SHA256SUMS に単体エンジンが記載されていません。"),
    ("The engine digest disagrees with SHA256SUMS.", "エンジンの公開ダイジェストが SHA256SUMS と一致しません。"),
    ("The engine file failed its SHA-256 check.", "エンジンのファイルが SHA-256 検証に失敗しました。"),
    ("The engine version disagrees with the release tag.", "エンジンの版がリリースタグと一致しません。"),
    ("Cannot identify the new engine's cuBLAS dependency.", "新しいエンジンの cuBLAS 依存を判定できません。"),
    ("The current engine folder is missing.", "現在のエンジンのフォルダーが見つかりません。"),
    ("Cannot identify the current engine's cuBLAS dependency.", "現在のエンジンの cuBLAS 依存を判定できません。"),
    ("The current engine's cuBLAS DLL is missing.", "現在のエンジンに必要な cuBLAS DLL が見つかりません。"),
    ("The new cuBLAS requires a release ZIP, but none was published.", "新しい cuBLAS に必要なリリース ZIP が公開されていません。"),
    ("The ZIP digest disagrees with SHA256SUMS.", "ZIP の公開ダイジェストが SHA256SUMS と一致しません。"),
    ("The release ZIP is missing {0}: {1}", "リリース ZIP に {0} がありません: {1}"),
    ("The release ZIP has an invalid size for {0}.", "リリース ZIP 内の {0} の長さが不正です。"),
    ("The release ZIP did not fully extract {0}.", "リリース ZIP 内の {0} を完全に展開できませんでした。"),
    ("The release ZIP is missing the NVIDIA license: {0}", "リリース ZIP に NVIDIA のライセンスがありません: {0}"),
    ("The release ZIP has an invalid NVIDIA license size.", "リリース ZIP 内の NVIDIA ライセンスの長さが不正です。"),
    ("Cannot obtain the AppContainer SID: {0}", "AppContainer SID を取得できません: {0}"),
    ("Cannot read the AppContainer SID: {0}", "AppContainer SID を読み取れません: {0}"),
    ("The engine update parent folder is missing.", "エンジンの更新先の親フォルダーが見つかりません。"),
    ("Cannot grant AppContainer access to {0}.", "AppContainer に {0} のアクセス権を付けられません。"),
    ("Cannot verify the access rights of {0}.", "{0} のアクセス権を検証できません。"),
    ("Engine updates are supported only on Windows.", "エンジンの更新は Windows でのみ利用できます。"),
    ("Cannot locate the Windows system directory.", "Windows のシステムフォルダーを特定できません。"),
    ("It downloads in the background and asks before restarting.", "バックグラウンドでダウンロードし、再起動の前に確認します。"),
    ("It downloads a verified engine in the background and uses it on the next engine start.", "検証したエンジンをバックグラウンドでダウンロードし、次のエンジン起動から使います。"),
    ("Dogmind {0} is up to date.", "Dogmind {0} は最新です。"),
    ("Dogmind {0} is available.", "Dogmind {0} の新しいバージョンがあります。"),
    ("Open the release page", "リリースページを開く"),
    ("Update now (Dogmind restarts)", "今すぐ更新 (Dogmind が再起動します)"),
    ("Downloading… {0}%", "ダウンロード中… {0}%"),
    ("Later", "あとで"),
    ("Dogmind {0} is available. Open the app to update.", "Dogmind {0} の新しいバージョンがあります。アプリを開いて更新してください。"),
    ("Dogmind {0} is ready to install. Open the app to update.", "Dogmind {0} をインストールする準備ができました。アプリを開いて更新してください。"),
    ("No release has been published yet.", "公開されているリリースはまだありません。"),
    ("This test build asks no one.", "このテストビルドはどこにも問い合わせません。"),
    ("Could not reach GitHub.", "GitHub に接続できませんでした。"),
    ("GitHub did not answer in time.", "GitHub からの応答が時間内にありませんでした。"),
    ("GitHub answered with an error ({0}). Try again later.", "GitHub がエラーを返しました ({0})。しばらくしてからもう一度お試しください。"),
    ("GitHub's answer could not be read.", "GitHub からの応答を読み取れませんでした。"),
    ("Dogmind asks GitHub for the newest release every six hours, and when you bring the window back from the tray after an hour. It sends only its name and version. When there is a newer one, it says so on the main screen, downloads the setup in the background and checks it, and restarts into it only when you press Restart to update.", "Dogmind は 6 時間ごとと、タスクトレイから 1 時間ぶりに開いたときに、GitHub に最新のリリースを問い合わせます。送るのは名前とバージョンだけです。新しいリリースがあるとメイン画面で通知し、セットアップをバックグラウンドでダウンロードして検証し、「再起動して更新」を押したときだけ再起動して更新します。"),
    ("Downloading Dogmind {0}… {1}%", "Dogmind {0} をダウンロードしています… {1}%"),
    ("Dogmind {0} is ready to install.", "Dogmind {0} をインストールする準備ができました。"),
    ("Update: Dogmind {0}, Straydog {1}", "更新: Dogmind {0}・Straydog {1}"),
    ("Some folders of this workspace are deeper, or more, than the app looks through before and after a command: a git repository there is not guarded, and a command could change its hooks, which git would run outside the sandbox when you use it there.", "このワークスペースには、コマンドの前後にアプリが確認する深さや量を超えるフォルダがあります。その先の git リポジトリは守られていないため、コマンドがその hooks を書き換えられます。そこで git を使うと、それがサンドボックスの外で実行されます。"),
    ("Straydog {0} is ready.", "Straydog {0} の準備ができました。"),
    ("The update download was cancelled, and its partial file deleted. The next automatic look tries again.", "更新のダウンロードを中止し、途中のファイルを削除しました。次の自動確認でもう一度試します。"),
    ("The update was not downloaded: this connection is metered. Check for updates downloads it anyway.", "更新はダウンロードしませんでした。この接続は従量制です。「更新を確認」を押すとダウンロードします。"),
    ("The update could not be downloaded: GitHub could not be reached. Its partial file is deleted, and the next automatic look tries again.", "更新をダウンロードできませんでした。GitHub に接続できません。途中のファイルは削除しました。次の自動確認でもう一度試します。"),
    ("The update could not be downloaded: GitHub answered with an error ({0}). The next automatic look tries again.", "更新をダウンロードできませんでした。GitHub がエラーを返しました ({0})。次の自動確認でもう一度試します。"),
    ("The update was not downloaded: its address is not one Dogmind accepts. Nothing was changed.", "更新はダウンロードしませんでした。Dogmind が受け付けないアドレスです。何も変更していません。"),
    ("The download did not match the size and hash GitHub published, so it was deleted. Nothing was run or changed. The next automatic look tries again.", "ダウンロードしたファイルが GitHub の公開しているサイズとハッシュに一致しなかったため、削除しました。何も実行も変更もしていません。次の自動確認でもう一度試します。"),
    ("The update could not be saved: {0}. Its partial file is deleted, and the next automatic look tries again.", "更新を保存できませんでした: {0}。途中のファイルは削除しました。次の自動確認でもう一度試します。"),
    ("The downloaded update is gone. Check for updates to download it again.", "ダウンロードした更新が見つかりません。「更新を確認」でもう一度ダウンロードしてください。"),
    ("The update could not be started: {0}", "更新を開始できませんでした: {0}"),
    ("Close", "閉じる"),
    ("How should the model run?", "モデルをどう動かしますか?"),
    ("Another computer, or an online service", "別のコンピューター、またはオンラインサービス"),
    ("Found ANTHROPIC_API_KEY in the environment", "環境変数 ANTHROPIC_API_KEY が見つかりました"),
    ("Skip for now", "あとで設定する"),
    ("Your Claude API key", "Claude の API キー"),
    ("Begin", "はじめる"),
    ("Continue while it downloads", "ダウンロードしながら次へ"),
    ("Writing {0}", "{0} を書いています"),
    ("Writing a file", "ファイルを書いています"),
    ("Click to see what it is writing", "クリックで書いている内容を表示"),
    ("Click to hide what it is writing", "クリックで書いている内容を隠す"),
    (", ", "・"),
    ("exit code {0}", "終了コード {0}"),
    ("Tool calls", "ツールの呼び出し"),
    ("Show or hide these calls", "これらの呼び出しを表示 / 隠す"),
    ("Click to show these calls", "クリックで呼び出しの一覧を表示"),
    ("Click to hide these calls", "クリックで呼び出しの一覧を隠す"),
    ("Went back: 1 file restored.\n", "戻しました: 1 ファイルを復元しました。\n"),
    ("Went back: {0} files restored.\n", "戻しました: {0} ファイルを復元しました。\n"),
    ("Could not connect: {0}", "接続できませんでした: {0}"),
    ("The server refused the API key. Check it in Settings.", "サーバーが API キーを受け付けませんでした。設定を確認してください。"),
    ("No answer from {0}. Is it running?", "{0} から応答がありません。起動していますか?"),
    // /status.
    ("not found", "見つかりません"),
    ("Provider", "接続先"),
    ("Connection", "接続"),
    ("Folder", "フォルダー"),
    ("Branch", "ブランチ"),
    ("Session", "セッション"),
    ("Approvals", "承認"),
    ("Web", "Web"),
    ("Effort", "思考"),
    ("Conversation", "会話"),
    ("Document", "ドキュメント"),
    ("Conversation length", "会話の長さ"),
    ("none", "なし"),
    ("not saved yet", "未保存"),
    ("off", "オフ"),
    ("on, with DuckDuckGo and Bing", "オン (DuckDuckGo と Bing)"),
    ("on, with Brave", "オン (Brave)"),
    ("on, with DuckDuckGo and Bing: the search key could not be read", "オン (DuckDuckGo と Bing): 検索キーを読み取れませんでした"),
    ("{0} of {1} tokens", "{0} / {1} token"),
    // Slash commands' answers.
    ("This session has no messages yet.", "このセッションにはまだメッセージがありません。"),
    ("Stop the work first.", "先に作業を止めてください。"),
    ("Asking again.", "もう一度送ります。"),
    ("Copied the last answer.", "最後の回答をコピーしました。"),
    ("Could not copy to the clipboard. Try again.", "クリップボードにコピーできませんでした。もう一度お試しください。"),
    ("Last answer: {0} tok/s.", "最後の回答は {0} tok/s です。"),
    ("{0} metered requests: {1} prompt tokens, {2} written.", "実測 {0} リクエスト。入力 {1} token、生成 {2} token。"),
    ("No token usage has been reported for this session.", "このセッションのトークン使用量はまだ報告されていません。"),
    ("Cache hit rate: {0}% ({1} of {2} prompt tokens with cache data).", "キャッシュヒット率 {0}%（キャッシュ情報のある入力 {2} token のうち {1} token）。"),
    ("Cache hit rate: unavailable.", "キャッシュヒット率は不明です。"),
    ("Conversation length: {0} of {1} tokens.", "会話の長さは {0} / {1} token です。"),
    ("Conversation length: {0} tokens (limit unknown).", "会話の長さは {0} token です（上限不明）。"),
    ("Nothing to show yet. Name a file: /preview page.html", "表示できるものがまだありません。ファイルを指定してください: /preview page.html"),
    ("The user profile could not be located.", "ユーザープロファイルが見つかりません。"),
    ("Available to import with /mcp import NAME:\n{0}", "/mcp import 名前 で取り込めるサーバー\n{0}"),
    ("No import candidate named {0}. Use /mcp candidates to list names.", "{0} という取り込み候補はありません。/mcp candidates で名前を確認できます。"),
    ("{0} is already configured in Dogmind.", "{0} は Dogmind に登録済みです。"),
    ("Starting {0}.", "{0} を起動しています。"),
    ("Added {0}. The server is starting.", "{0} を追加しました。サーバーを起動しています。"),
    ("Use /mcp for status, /mcp candidates to list names, or /mcp import [NAME].", "状態は /mcp、候補一覧は /mcp candidates、取り込みは /mcp import [名前] で確認・操作できます。"),
    ("{0} servers added to {1}. They are starting.", "{0} 個のサーバーを {1} に追加しました。起動しています。"),
    ("Could not read all MCP settings from {0}. Check the file format and permissions.", "{0} から読み込めなかった MCP 設定があります。ファイルの書式と読み取り権限を確認してください。"),
    ("Claude and Codex list no server that is not here already.", "Claude と Codex の設定に、まだ取り込んでいないサーバーはありません。"),
    ("No server yet. {0} lists configured servers. Use /mcp candidates to find one to import.", "登録済みサーバーはありません。設定ファイルは {0} です。/mcp candidates で取り込み候補を確認できます。"),
    ("The notes in {0} could not be read ({1}). The file is left as it is.", "{0} のメモを読めませんでした（{1}）。ファイルはそのままにしてあります。"),
    ("Notes the model forgot are kept in {0}, so that you can get one back.", "モデルが忘れたメモは {0} に残してあります。戻したいときはそこからコピーしてください。"),
    ("Notes the model forgot are kept, encrypted, in {0}. The latest:\n{1}", "モデルが忘れたメモは、暗号化して {0} に残してあります。直近のもの:\n{1}"),
    ("The notes the model forgot, in {0}, could not be read ({1}). The file is left as it is.", "モデルが忘れたメモ ({0}) を読めませんでした ({1})。ファイルはそのままにしてあります。"),
    (dogmind_agent::workspace_grants::NOT_TAKEN_BACK, "コマンドが書き込めるようにしていた分の一部を、Windows が変更を拒んだため取り消せませんでした。一覧には残してあり、アプリを起動するたびにやり直します。"),
    ("Nothing is kept yet. The model keeps what later sessions would want, and you can ask it to.", "保持している内容はまだありません。後のセッションで役立つことはモデルが記録します。頼んで記録させることもできます。"),
    ("Every folder on PATH is open to sandboxed commands.", "PATH のフォルダーはすべてサンドボックス内のコマンドから使えます。"),
    ("Windows will ask to let sandboxed commands read and run: {0}. Nothing else changes.", "サンドボックス内のコマンドに {0} の読み取りと実行を許可するか、Windows が確認します。他は変わりません。"),
    ("Straydog is not what this session is connected to, so it has no dashboard to open.", "このセッションの接続先は Straydog ではないので、開けるダッシュボードがありません。"),
    ("The thinking is shown.", "思考を表示します。"),
    ("The thinking is hidden.", "思考を隠します。"),
    ("Safe commands run without asking.", "安全なコマンドは確認なしで実行します。"),
    ("Every command asks.", "すべてのコマンドで確認します。"),
    ("No such command: {0}. /help lists them.", "{0} というコマンドはありません。/help で一覧を見られます。"),
    ("Enter {0} alone to run it. To send this draft to the model, put backticks around {0}.", "コマンドを実行するには {0} だけを入力してください。この文をモデルに送るには、{0} をバッククォートで囲んでください。"),
    ("There is nothing to find in yet.", "検索できる内容がまだありません。"),
    ("This session has nothing to go back to yet.", "このセッションにはまだ戻れる地点がありません。"),
    ("This workbook cannot be shown: {0}", "このブックは表示できません: {0}"),
    ("Sheets: {0} (the first is shown)", "シート: {0}(最初のシートを表示しています)"),
    ("{0} rows and {1} columns: the first {2} rows and {3} columns are shown.", "{0} 行 {1} 列あります。最初の {2} 行 {3} 列を表示しています。"),
    ("Changed in this answer", "この回答で変更したファイル"),
    ("1 file", "1 件"),
    ("{0} files", "{0} 件"),
    ("Open in its app", "既定のアプリで開く"),
    ("Show in Explorer", "エクスプローラーで表示"),
    ("Show beside the conversation", "会話の横に表示"),
    ("Files for you", "確認してほしいファイル"),
    ("a version in the making", "途中の版"),
    ("Question", "質問"),
    ("Send", "送信"),
    ("Suggested", "おすすめ"),
    ("Write your own answer…", "自分の言葉で答える…"),
    ("Not answered", "回答なし"),
    ("Your answer: {0}", "あなたの答え: {0}"),
    ("Plan", "計画"),
    ("Carry it out", "実行する"),
    ("Change…", "変更…"),
    ("Approved", "承認しました"),
    ("Change requested: {0}", "変更を依頼: {0}"),
    ("Not decided", "未決定"),
    ("What should change in the plan?", "計画のどこを変えますか?"),
    ("It has a plan for you.", "計画を提案しています。"),
    ("What this session works toward, kept across turns: /goal text, /goal clear", "このセッションの目標。ターンをまたいで保つ: /goal 目標、/goal clear"),
    ("Goal: {0}", "目標: {0}"),
    ("Goal", "目標"),
    ("Clear the goal", "目標を消す"),
    ("No goal is set: /goal text sets one.", "目標はありません。/goal で設定できます。"),
    ("That session is at work: stop it first.", "そのセッションは作業中です。先に止めてください。"),
    // The window.
    ("New session", "新しいセッション"),
    ("plus|New session", "plus|新しいセッション"),
    ("settings|Settings", "settings|設定"),
    ("Rejected", "却下しました"),
    ("{0} failed", "{0} 件が失敗"),
    ("tabs and spaces only", "タブと空白だけが違います"),
    ("line endings only (CRLF → LF)", "改行コードだけの変更（CRLF → LF）"),
    ("line endings only (LF → CRLF)", "改行コードだけの変更（LF → CRLF）"),
    ("{0}  ·  {1} risk", "{0}  ·  リスク: {1}"),
    ("safe", "安全"),
    ("low", "低"),
    ("medium", "中"),
    ("high", "高"),
    ("Reason or a word with your yes (optional)", "理由や、許可に添える一言 (任意)"),
    ("Find in this conversation", "この会話を検索"),
    ("Search sessions", "セッションを検索"),
    ("Yes (Y)", "承認 (Y)"),
    ("For this session (S)", "このセッション中 (S)"),
    ("Allows every tool of {0}, with no card, until this session ends. Nothing is saved.", "このセッションが終わるまで、{0} のツールはすべてカードなしで動きます。保存はしません。"),
    ("allowed for the session", "このセッション中は許可"),
    ("Always (A)", "常に許可 (A)"),
    ("No (N)", "却下 (N)"),
    ("Message Dogmind", "Dogmind にメッセージ"),
    ("working", "作業中"),
    ("ready", "準備完了"),
    ("ready · Straydog", "準備完了 · Straydog"),
    ("not connected", "未接続"),
    ("no engine", "エンジンなし"),
    ("no model yet", "モデル未導入"),
    ("setting up the model", "モデルを準備中"),
    ("starts when you write", "入力すると起動します"),
    ("this address is not from your messages, a search or a page, and an address can carry data out", "このアドレスはあなたのメッセージにも検索結果にもページにも出ていません。アドレスにはデータを載せて外へ送れます。"),
    ("web content is in this conversation, and an address can carry data out in its path", "この会話にはウェブの内容が含まれています。アドレスのパスにもデータを載せて外へ送れます。"),
    ("this query looks like it holds a secret or a private path, and it would go to a search index", "この検索語には秘密の値か個人のパスが含まれているようです。検索エンジンに送られます。"),
    ("the engine stopped", "エンジン停止"),
    ("connecting", "接続中"),
    ("the engine did not start: {0}", "エンジンを起動できませんでした: {0}"),
    ("this plan offers no models", "このプランで使えるモデルがありません"),
    ("Claude needs an API key", "Claude には API キーが必要です"),
    // The folder.
    ("Choose a folder...", "フォルダーを選択..."),
    ("Choose a folder", "フォルダーを選択"),
    ("Choose a workspace", "ワークスペースを選択"),
    ("Search workspaces", "ワークスペースを検索"),
    ("Recent workspaces", "最近のワークスペース"),
    ("No workspace matches", "一致するワークスペースはありません"),
    ("New session here", "ここで新しいセッション"),
    // Text menus.
    ("Cut", "切り取り"),
    ("Copy", "コピー"),
    ("Copy this answer", "この回答をコピー"),
    ("Copy this code", "このコードをコピー"),
    // The trajectory page.
    ("Trajectory", "軌跡"),
    ("Turn", "ターン"),
    ("Requests", "リクエスト"),
    ("Prefill s", "準備 秒"),
    ("Generation s", "生成 秒"),
    ("Tools s", "ツール 秒"),
    ("Wall s", "合計 秒"),
    ("All turns", "全ターン"),
    ("Turn {0}", "ターン {0}"),
    ("{0} characters", "{0} 文字"),
    ("no end recorded (to last event)", "終了記録なし（最終記録まで）"),
    ("incomplete turns use last event", "終了記録のない分は最終記録まで"),
    ("prompt {0}", "入力 {0}"),
    ("cached {0}%", "キャッシュ {0}%"),
    ("cached —", "キャッシュ —"),
    ("about {0} tokens", "約 {0} token"),
    ("{0} tokens", "{0} token"),
    ("{0} tok/s", "{0} tok/s"),
    ("repeats {0} ({1})", "{0} のやり直し ({1})"),
    ("its steps are in {0}", "ステップは {0} にあります"),
    ("Starting…", "開始しています…"),
    ("Paste", "貼り付け"),
    ("Select all", "すべて選択"),
    // The tray.
    ("Open Dogmind", "Dogmind を開く"),
    ("Quit Dogmind", "Dogmind を終了"),
    ("Dogmind is waiting for you", "Dogmind が確認を待っています"),
    ("It asks to use {0}.", "{0} の使用を求めています。"),
    ("Dogmind has finished", "Dogmind の作業が終わりました"),
    ("Dogmind stopped with an error", "Dogmind はエラーで止まりました"),
    ("The window is too narrow for the preview: make it wider.", "ウィンドウが狭くてプレビューを表示できません。広げてください。"),
    ("The engine is not ready yet: ask again once it is.", "エンジンの準備がまだです。準備ができてからもう一度お試しください。"),
    ("The work is done.", "作業が完了しました。"),
    ("Dogmind is still here", "Dogmind は動作を続けています"),
    ("It keeps running in the tray, with the engine loaded. Quit it from the tray icon's menu.", "エンジンを読み込んだままタスクトレイに常駐します。終了はトレイアイコンのメニューからどうぞ。"),
    // The approval card.
    ("\n\nin {0}", "\n\n場所: {0}"),
    ("As written: {0}", "モデルが書いた行: {0}"),
    ("{0}\n... and {1} more characters", "{0}\n... 残り {1} 文字"),
    ("Always saves: {0}", "常に許可で保存されるルール: {0}"),
    ("Always allows this file, for this session: {0}", "常に許可: このセッションの間、このファイル: {0}"),
    ("Always allows this on the network, for this session: {0}", "常に許可: このセッションの間、次のネットワーク利用: {0}"),
    ("Always allows each part of this line (sites for this session): {0}", "常に許可: この行の部分ごとに(サイトはこのセッションの間): {0}"),
    ("Always trusts what {0} returns, from now on. Settings > Tools turns it off.", "常に許可: 以後、{0} の返す内容を信頼します。設定 > ツール でオフにできます。"),
    ("Always allows cargo in this workspace, for this session: {0}", "常に許可: このセッションの間、このワークスペースでの cargo: {0}"),
    ("Always runs this workspace's commands outside the sandbox, as you, for this session: {0}", "常に許可: このセッションの間、このワークスペースのコマンドをサンドボックスの外であなたとして実行: {0}"),
    ("Always allows this tool, whatever it is given, for this session.", "常に許可: このセッションの間、このツール (引数を問わず)。"),
    ("Always cannot be used for this line.", "この行には常に許可を使えません。"),
    ("Folders commands can read", "コマンドが読めるフォルダー"),
    ("Commands can read everything in these folders, and that includes any keys or passwords kept there. They cannot write there, and the network stays off unless you approve it. Files that look like keys are left out only if they are there when you add the folder, not ones made later.", "コマンドはこれらのフォルダーの中身をすべて読めます。そこに置かれた鍵やパスワードも読めます。書き込みはできず、ネットワークも許可しない限り使えません。鍵に見えるファイルを除外するのは、追加したときに既にあったものだけで、後から作られたものは除外されません。"),
    ("Add a folder...", "フォルダーを追加..."),
    ("Stop", "停止"),
    ("Stopping, and undoing what was done...", "停止して、元に戻しています..."),
    ("Opening {0}: {1} so far", "{0} を開いています: ここまで {1} 件"),
    ("Taking back {0}: {1} so far", "{0} の許可を取り消しています: ここまで {1} 件"),
    ("Not finished: this is put right when the app next starts.", "未完了です。次にアプリを起動したときに整えます。"),
    ("{0} that looked like keys when it was added are left out.", "追加したときに鍵に見えた {0} 件は除外されています。"),
    ("{0} could not be changed, so commands cannot read those.", "{0} 件は変更できなかったため、コマンドからは読めません。"),
    ("Commands can now read {0}. {1} that look like keys were left out, as they are now: one made later can be read.", "コマンドが {0} を読めるようになりました。鍵に見える {1} 件は今の時点で除外しました。後から作られたものは読めます。"),
    ("Commands can now read {0}.", "コマンドが {0} を読めるようになりました。"),
    ("Stopped, and all of it undone.", "停止し、すべて元に戻しました。"),
    ("Commands can no longer read {0}. A file moved out of it while it was on this list keeps that permission, so a command could read it where it can reach it: resetting that file's permissions ends that.", "コマンドは {0} を読めなくなりました。一覧にある間にこのフォルダーから移動したファイルにはこの許可が残るため、コマンドが届く場所にあれば読めます。そのファイルのアクセス権をリセットすると読めなくなります。"),
    ("Commands can no longer read {0}, which had moved to {1}. A file moved out of it while it was on this list keeps that permission, so a command could read it where it can reach it: resetting that file's permissions ends that.", "{1} に移動していた {0} を、コマンドは読めなくなりました。一覧にある間にこのフォルダーから移動したファイルにはこの許可が残るため、コマンドが届く場所にあれば読めます。そのファイルのアクセス権をリセットすると読めなくなります。"),
    ("{0} is no longer on its drive, so nothing there was left to take back. If it was copied somewhere with its permissions, that copy can still be read.", "{0} はドライブ上にもうないため、取り消すものはありませんでした。アクセス権ごとどこかにコピーされていた場合、そのコピーはまだ読めます。"),
    ("It is no longer on its drive. Remove it to take it off this list.", "ドライブ上にもうありません。削除すると一覧から消えます。"),
    ("Its drive is not here.", "ドライブが接続されていません。"),
    ("{0} does not look like this app's folder, so nothing in it was removed.", "{0} はこのアプリのフォルダーではないようなので、中のものは削除していません。"),
    ("{0} may still be open to commands: what was given could not be taken back.", "{0} はまだコマンドから使える状態かもしれません。許可を取り消せませんでした。"),
    ("The list of folders opened to commands could not be read, so what it named may still be open to them. It is kept here, for anyone who wants to look.", "コマンドに開いたフォルダーの一覧を読めなかったため、そこにあったフォルダーはまだコマンドから読める状態かもしれません。一覧はここに残してあります。"),
    ("The drive it was on is not here, so what it was given cannot be taken back yet. It stays on the list, and that is tried again each time the app starts.", "ドライブが接続されていないため、まだ許可を取り消せません。一覧に残し、アプリを起動するたびにもう一度試します。"),
    ("{0} could not all be taken back, and the app will try again when it next starts: {1}", "{0} の許可をすべては取り消せませんでした。次にアプリを起動したときにもう一度試します: {1}"),
    ("That is not a folder.", "それはフォルダーではありません。"),
    ("That is too wide to open to commands: name a project or data folder inside it.", "範囲が広すぎるため、コマンドに開けません。その中のプロジェクトやデータのフォルダーを指定してください。"),
    ("That is a place keys are kept, so it cannot be opened to commands.", "そこは鍵が保管されている場所なので、コマンドに開けません。"),
    ("That is inside a folder already named, or holds one: remove that one first.", "すでに指定したフォルダーの中にあるか、それを含んでいます。先にそちらを外してください。"),
    ("Windows would not let its access be changed.", "Windows がアクセス権の変更を許可しませんでした。"),
    ("Always allows this folder, for this session: {0}", "常に許可: このセッションの間、このフォルダー: {0}"),
    ("Always allows this exact call, for this session.", "常に許可: このセッションの間、これと同じ呼び出し。"),
    // The panel on the right.
    ("{0} in conflict", "競合 {0}"),
    ("Preview", "プレビュー"),
    ("Tasks", "タスク"),
    ("and {0} more", "ほか {0} 件"),
    ("Changes", "変更"),
    ("and {0} more: /diff", "ほか {0} 件: /diff"),
    ("Web content is here: network commands ask", "Web の内容を含むため、ネットワークを使うコマンドは確認します"),
    // The preview.
    ("{0}: starting...", "{0}: 起動中..."),
    ("There was no vision file to turn on or off any more: nothing was changed.", "切り替える画像用ファイルがもうありません。何も変更していません。"),
    ("Shown as {0}.", "{0} として表示しています。"),
    ("an encoding it does not know", "不明な文字コード"),
    ("{0} is gone. Nothing is shown until it is written again.", "{0} がなくなりました。もう一度書かれるまで何も表示しません。"),
    ("{0} requests to outside were blocked here. Open in browser to let them through.", "外部への通信を {0} 件ブロックしました。通すにはブラウザーで開いてください。"),
    ("There is no {0} in this folder.", "このフォルダーに {0} はありません。"),
    ("The preview shows web pages, pictures, PDFs, Markdown and source files.", "プレビューできるのは Web ページ、画像、PDF、Markdown、ソースファイルです。"),
    ("Only the first {0} KB are shown.", "先頭の {0} KB だけを表示しています。"),
    ("This file is not text, so it has no preview.", "このファイルはテキストではないため、プレビューできません。"),
    ("The preview shows what is in this folder.", "プレビューできるのはこのフォルダー内のファイルです。"),
    ("The preview did not open: {0}", "プレビューを開けませんでした: {0}"),
    ("The page did not open: {0}", "ページを開けませんでした: {0}"),
    ("/browse opens an http or https address, as http://localhost:5173 or 192.168.1.20:8080.", "/browse は http か https のアドレスを開きます (例: http://localhost:5173、192.168.1.20:8080)。"),
    ("The preview needs the WebView2 runtime of Windows, which did not start: {0}", "プレビューには Windows の WebView2 ランタイムが必要ですが、起動できませんでした: {0}"),
    // Panels.
    ("Delete this session?", "このセッションを削除しますか？"),
    ("Delete", "削除"),
    ("Keep it", "残す"),
    ("Thinking", "思考"),
    ("Safe commands", "安全なコマンド"),
    ("Language of answers", "回答の言語"),
    ("Display language", "表示言語"),
    ("Appearance", "外観"),
    ("Your instructions", "カスタム指示"),
    ("Data folder", "データフォルダー"),
    ("Kind", "種類"),
    ("No changes.", "変更はありません。"),
    ("On this PC, with Straydog", "この PC で (Straydog)"),
    ("Codex, with a ChatGPT plan", "Codex (ChatGPT プラン)"),
    ("Claude, with an API key", "Claude (API キー)"),
    ("Continue", "続ける"),
    ("Where is the server?", "サーバーはどこにありますか？"),
    ("Back", "戻る"),
    ("Help", "ヘルプ"),
    ("Done", "完了"),
    ("Privacy", "プライバシー"),
    ("If you forget the passphrase and lose the recovery code, the conversations cannot be read by anyone.", "パスフレーズを忘れ、回復コードも失うと、会話は誰にも読めなくなります。"),
    ("Conversations, and the notes the model keeps, are stored as plain text in this app's folder. They can be encrypted, under a passphrase that only you know.", "会話と、モデルが残すメモは、このアプリのフォルダーに平文で保存されています。あなただけが知るパスフレーズで暗号化できます。"),
    ("Conversations are encrypted: each message, each picture and each note the model keeps. The key is kept only under your passphrase, under a recovery code and, if you chose it, under your Windows account.", "会話は暗号化されています。メッセージ、画像、モデルが残すメモのすべてです。鍵は、あなたのパスフレーズ、回復コード、そして選んだ場合は Windows のアカウントのもとにだけ保存されます。"),
    ("Remember on this PC", "この PC で覚える"),
    ("With this on, Dogmind asks for nothing when it starts on this PC. The passphrase and the recovery code still open the conversations on another PC, or after Windows is installed again.", "オンにすると、この PC で Dogmind を起動するときに何も聞きません。別の PC や、Windows を入れ直したあとでも、パスフレーズと回復コードで会話を開けます。"),
    ("Not encrypted: the files of your workspaces and the copies kept to undo an edit (they lie in the workspace as they are), the timing records of a session (counts, times and names, never what was said), and the settings.", "暗号化しないもの: ワークスペースのファイルと、編集を元に戻すために残すそのコピー(ワークスペースにはもともとそのまま置かれています)、セッションの計測記録(回数、時間、名前だけで、話した内容は含みません)、設定。"),
    ("Keep the conversation's state for the next start", "次の起動のために会話の状態を残す"),
    ("When the app stops the engine, the engine keeps the state of the conversation it held, so that its next start goes on from it and does not read the conversation again. The state is sealed for this Windows account, as the engine's other saved state is.", "アプリがエンジンを停止するとき、エンジンは直前の会話の状態を保存します。次の起動ではその続きから再開でき、会話をもう一度読み込む必要がありません。保存する状態は、エンジンが保存するほかの状態と同じく、この Windows アカウントで保護されます。"),
    ("Off: the conversations are encrypted and not remembered on this PC, and a state sealed for the Windows account would be readable without the passphrase. Tick Remember on this PC to allow it.", "オフ: 会話を暗号化していて、「この PC で覚える」が無効です。Windows アカウントで保護した状態は、パスフレーズなしで読めてしまいます。有効にするには「この PC で覚える」にチェックを入れてください。"),
    ("Dogmind is keeping the conversation for the next start", "Dogmind は次の起動のために会話を保存しています"),
    ("Choose a passphrase for your conversations. Then you are shown a recovery code, once. If you forget the passphrase, the recovery code is the only way back: with neither, the conversations cannot be read by anyone.", "会話のパスフレーズを決めてください。そのあと回復コードを一度だけ表示します。パスフレーズを忘れたときに戻る方法は回復コードだけで、どちらもなければ会話は誰にも読めません。"),
    ("Passphrase", "パスフレーズ"),
    ("Again", "もう一度"),
    ("Every conversation and note you have is encrypted now, one at a time, and new ones as they begin. With the box ticked, Dogmind asks for nothing when it starts on this PC.", "今ある会話とメモをすべて 1 件ずつ暗号化し、新しい会話は始まるときから暗号化します。チェックを入れておくと、この PC で Dogmind を起動するときに何も聞きません。"),
    ("New passphrase", "新しいパスフレーズ"),
    ("The conversations are not touched, and the recovery code still works.", "会話には手を加えず、回復コードもそのまま使えます。"),
    ("A new recovery code replaces the old one, which stops working. The passphrase stays as it is. The new code is shown once.", "新しい回復コードは古いものに置き換わり、古いコードは使えなくなります。パスフレーズはそのままです。新しいコードは一度だけ表示します。"),
    ("Every conversation and note is written back as plain text, and the key file is removed. Anyone who can open this app's folder can then read them.", "すべての会話とメモを平文に戻し、鍵のファイルを削除します。そのあとは、このアプリのフォルダーを開ける人なら誰でも読めます。"),
    ("Recovery code", "回復コード"),
    ("Write this code down and keep it somewhere safe. It is shown once, and nothing else keeps it. If you forget the passphrase, it is the only way back to your conversations; if you lose both, they cannot be read by anyone.", "このコードを書き留めて、安全な場所に保管してください。表示は一度だけで、ほかには保存されません。パスフレーズを忘れたとき会話に戻る方法はこのコードだけで、両方を失うと会話は誰にも読めません。"),
    ("{0} It is conversation-key.json in {1}. Put back a copy of it, and start Dogmind again.", "{0} 対象は {1} の conversation-key.json です。コピーを戻して、Dogmind をもう一度起動してください。"),
    ("Your conversations are encrypted. Type your passphrase to open them.", "会話は暗号化されています。開くにはパスフレーズを入力してください。"),
    ("Type the recovery code you were shown, and choose a new passphrase.", "表示された回復コードを入力し、新しいパスフレーズを決めてください。"),
    ("Change passphrase...", "パスフレーズを変更..."),
    ("Encrypt conversations...", "会話を暗号化..."),
    ("New recovery code...", "新しい回復コード..."),
    ("Turn off encryption...", "暗号化をやめる..."),
    ("Encrypt conversations", "会話を暗号化"),
    ("Encrypt", "暗号化する"),
    ("Change the passphrase", "パスフレーズの変更"),
    ("Change", "変更"),
    ("New recovery code", "新しい回復コード"),
    ("Make a new code", "新しいコードを作る"),
    ("Turn off encryption?", "暗号化をやめますか?"),
    ("Turn off encryption", "暗号化をやめる"),
    ("Encrypting conversations", "会話を暗号化しています"),
    ("Decrypting conversations", "会話を平文に戻しています"),
    ("Unlock your conversations", "会話のロックを解除"),
    ("Unlock", "ロック解除"),
    ("Use the passphrase instead", "パスフレーズを使う"),
    ("Use the recovery code instead", "回復コードを使う"),
    ("Use the copy", "コピーを使う"),
    (dogmind_agent::sandbox::MOVED, "このフォルダーは、アプリが準備した後で別の場所へのリンクに変わっています(コマンドが変えることがあります)。そのため、そこでは何も実行も許可もしていません。フォルダーそのものをワークスペースとしてもう一度開いてください。"),
    ("{0} It is conversation-key.json in {1}. The copy of it that Dogmind keeps beside it opens: open your conversations with that copy? The damaged file is kept as conversation-key.json.damaged.",
     "{0} 対象は {1} の conversation-key.json です。Dogmind が横に保存しているコピーなら開けます。このコピーで会話を開きますか？ 壊れたファイルは conversation-key.json.damaged として残します。"),
    ("The two passphrases are not the same.", "2 つのパスフレーズが一致しません。"),
    ("A conversation is at work. Let it finish or stop it first: the files are written to while it goes.", "会話が作業中です。先に終わらせるか止めてください。作業中はファイルに書き込まれます。"),
    ("Encrypting {0} of {1}...", "{1} 件中 {0} 件を暗号化しています..."),
    ("Decrypting {0} of {1}...", "{1} 件中 {0} 件を平文に戻しています..."),
    ("Encrypting...", "暗号化しています..."),
    ("Decrypting...", "平文に戻しています..."),
    ("It stopped: {0}. What was changed stays changed, and the next start of Dogmind finishes the rest.", "途中で止まりました: {0}。変更済みの分はそのままで、残りは次に Dogmind を起動したときに仕上げます。"),
    ("{0} conversations and notes are encrypted.", "{0} 件の会話とメモを暗号化しました。"),
    ("{0} conversations and notes are plain again, and the key file is removed.", "{0} 件の会話とメモを平文に戻し、鍵のファイルを削除しました。"),
    ("These could not be carried over, and were left out:", "次のものは引き継げず、除きました:"),
    ("The passphrase is changed.", "パスフレーズを変更しました。"),
    ("A new recovery code is made. The old one does not work any more.", "新しい回復コードを作りました。古いコードはもう使えません。"),
    (conversation_key::WRONG_SECRET, "違います。"),
    (conversation_key::LOCKED, "会話は暗号化されていて、まだロックが解除されていません。"),
    (conversation_key::OTHER_KEY, "この会話は別の鍵で暗号化されていて、この PC の鍵ではありません。"),
    (conversation_key::NOT_REMEMBERED, "Windows がこの PC 用に鍵を保存してくれなかったため、何も変更していません。"),
    (conversation_key::EMPTY_PASSPHRASE, "パスフレーズは空にできません。"),
    (conversation_key::KEYSTORE_DAMAGED, "会話の鍵を保存したファイルが壊れています。"),
    (conversation_key::NEWER_FORMAT, "この会話は、より新しい版の Dogmind が書いたものです。"),
    ("About Dogmind", "Dogmind について"),
    ("Settings", "設定"),
    ("Connect again", "再接続"),
    ("Engine's log", "エンジンのログ"),
    ("Dashboard", "ダッシュボード"),
    ("Name", "名前"),
    ("Save", "保存"),
    ("Save instructions.md as UTF-8 to edit it here.", "ここで指示を編集するには、instructions.md を UTF-8 で保存してください。"),
    ("Could not read instructions.md: {0}", "instructions.md を読み込めませんでした（{0}）。"),
    ("Cancel", "キャンセル"),
    ("Open a session", "セッションを開く"),
    ("Open", "開く"),
    ("{0}  ·  {1} messages", "{0}  ·  {1} 件のメッセージ"),
    ("Go back to the beginning of", "このターンの最初に戻る"),
    ("Files and chat", "ファイルと会話"),
    ("Files only", "ファイルのみ"),
    ("Chat only", "会話のみ"),
    ("no file changed since", "以降の変更なし"),
    ("1 file changed since", "以降 1 ファイルを変更"),
    ("{0} files changed since", "以降 {0} ファイルを変更"),
    ("  ·  files only", "  ·  ファイルのみ"),
    ("Skills", "スキル"),
    ("Looking...", "確認中..."),
    ("What may always run here", "ここで常に実行してよいもの"),
    ("Remove", "削除"),
    ("This exact command", "このコマンドそのもの"),
    ("Without asking", "確認なし"),
    ("Any command that starts so", "このように始まるコマンド"),
    ("No rules yet.", "ルールはまだありません。"),
    ("Browse...", "参照..."),
    ("Which model?", "どのモデルにしますか？"),
    ("Asking Straydog...", "Straydog に確認中..."),
    ("Use this", "これを使う"),
    ("In use", "使用中"),
    ("On this PC", "この PC にあるモデル"),
    ("To download", "ダウンロードできるモデル"),
    ("{0} kinds · {1}", "{0} 種類 · {1}"),
    ("{0} kinds · {1} to {2}", "{0} 種類 · {1}〜{2}"),
    ("Search models", "モデルを検索"),
    ("Verify", "検証"),
    ("Update", "更新"),
    ("Update available", "更新あり"),
    ("Quantization", "量子化"),
    ("Short of graphics memory", "グラフィックメモリ不足"),
    ("Improve Japanese (LoRA, {0})", "日本語を改善する (LoRA, {0})"),
    ("Downloading Japanese LoRA...", "日本語改善 LoRA をダウンロード中..."),
    ("The LoRA download address is not allowed.", "LoRA のダウンロード先アドレスは許可されていません。"),
    ("Too many redirects while downloading the LoRA file.", "LoRA ファイルのダウンロード中にリダイレクトが多すぎました。"),
    ("The LoRA download redirect had no destination.", "LoRA ダウンロードのリダイレクト先がありませんでした。"),
    ("The LoRA download redirected to an address that is not allowed.", "LoRA のダウンロードが許可されていないアドレスへリダイレクトされました。"),
    ("The downloaded LoRA file did not match the expected size.", "ダウンロードした LoRA ファイルのサイズが一致しませんでした。"),
    ("The downloaded LoRA file exceeded the expected size.", "ダウンロードした LoRA ファイルが想定サイズを超えました。"),
    ("The downloaded LoRA file ended early.", "LoRA ファイルのダウンロードが途中で終了しました。"),
    ("The downloaded LoRA file failed its SHA-256 check.", "ダウンロードした LoRA ファイルの SHA-256 検証に失敗しました。"),
    ("The model is set up, but the Japanese LoRA could not be downloaded ({0}). Turn it on in Settings > Models on this PC to try again.", "モデルのセットアップは完了しましたが、日本語改善 LoRA のダウンロードに失敗しました ({0})。「設定 > この PC のモデル」でオンにすると再試行できます。"),
    ("Download and use", "ダウンロードして使う"),
    ("Downloaded", "ダウンロード済み"),
    ("In use: this PC's Straydog runs it", "使用中: この PC の Straydog で動いています"),
    ("New", "新規"),
    ("New connection", "新しい接続先"),
    ("Where shall we work?", "どのフォルダーで作業しますか？"),
    ("Start here", "ここで始める"),
    ("Cancelling...", "キャンセル中..."),
    ("Cancel download", "ダウンロードを中止"),
    ("Download / verify", "ダウンロード / 検証"),
    ("Off", "オフ"),
    ("Japanese, always", "常に日本語"),
    ("English, always", "常に英語"),
    ("As you write: Japanese on this system", "入力に合わせる (この環境では日本語)"),
    ("Dark", "ダーク"),
    ("Light", "ライト"),
    ("As Windows is set", "Windows の設定に合わせる"),
    ("Choose one of these.", "この中から選んでください。"),
    ("Leave it out", "作らない"),
    ("Speed first (for a PC short of memory)", "速度優先 (メモリの少ない PC 向け)"),
    ("All", "すべて"),
    ("Experts kept", "保持する Expert 数"),
    ("Experts kept ({0})", "保持する Expert 数 ({0})"),
    ("Concurrent requests", "並列リクエスト数"),
    ("Concurrent requests ({0})", "並列リクエスト数 ({0})"),
    ("Concurrent requests ({0} active)", "並列リクエスト数 (現在 {0} スロット)"),
    ("Leaves out rarely used experts to save graphics memory and read prompts faster; answers may change slightly. Takes effect when the engine starts again.", "使用頻度の低い Expert を省いてグラフィックメモリを節約し、読み込みを高速化します（回答がわずかに変化する場合があります）。次回のエンジン起動から反映されます。"),
    ("Concurrent request slots (Auto adapts to free graphics memory; fixed counts may split conversation length or fall back to 1 when memory is tight). Takes effect when the engine starts again.", "同時処理スロット数（自動は空きグラフィックメモリに応じて最適化。固定数指定時はメモリ不足で会話の長さ分割や 1 へのフォールバックが起きる場合があります）。次回のエンジン起動から反映されます。"),
    ("On: faster, answers change a little", "オン: 速くなり、答えが少し変わります"),
    ("Takes effect when the engine starts again", "エンジンを起動し直すと効きます"),
    ("(no title)", "(無題)"),
    ("No session has that", "該当するセッションはありません"),
    ("Rename...", "名前を変更..."),
    ("Delete...", "削除..."),
    ("Working", "作業中"),
    ("Choose a connection to move.", "移動する接続先を選んでください。"),
    ("Saved.", "保存しました。"),
    ("No changes", "変更なし"),
    ("Download stopped. What has arrived stays in the folder, and downloading again goes on from there.", "ダウンロードを中止しました。受信済みの分はフォルダーに残り、次回はその続きから再開します。"),
    ("Choose a model from the list.", "リストからモデルを選んでください。"),
    ("Choose a folder for the model.", "モデルのフォルダーを選んでください。"),
    ("Setting up {0}...", "{0} を準備中..."),
    ("Straydog is not what is connected, so it has no dashboard to open.", "接続先が Straydog ではないので、開けるダッシュボードがありません。"),
    ("Choose a turn.", "ターンを選んでください。"),
    ("That part of the conversation was compacted or rewound past: only its files can go back.", "その部分の会話は圧縮済みか巻き戻し済みのため、ファイルしか戻せません。"),
    ("Choose a rule.", "ルールを選んでください。"),
    ("Choose a folder from the list, or another one.", "リストのフォルダーか、別のフォルダーを選んでください。"),
    ("A session needs a folder to work in: choose one.", "セッションには作業フォルダーが必要です。選んでください。"),
    ("Providers", "接続先"),
    ("Models on this PC", "この PC のモデル"),
    ("General", "全般"),
    // Tools.
    ("Read", "読み取り"),
    ("List", "一覧"),
    ("Find", "ファイル検索"),
    ("Search", "内容検索"),
    ("Diff", "差分"),
    ("Edit", "編集"),
    ("Write", "書き込み"),
    ("Run", "実行"),
    ("Check a command", "コマンドの確認"),
    ("Stop a command", "コマンドの停止"),
    ("Skill", "スキル"),
    ("Remember", "覚える"),
    ("Forget", "忘れる"),
    ("Web search", "Web 検索"),
    ("Read the web", "Web 読み取り"),
    // What the agent says.
    (llm::SERVER_GONE, "サーバーから応答がなくなりました。会話はそのまま残っています。サーバーが動いているか確認してから、もう一度送ってください。"),
    (llm::SERVER_OUT_OF_MEMORY, "サーバーがメモリ不足で停止しました。会話はそのまま残っています。サーバーのメモリを空けてから、もう一度送ってください。"),
    (llm::ENGINE_GONE, "エンジンが停止しました。会話はそのまま残っています。もう一度入力するとエンジンが再起動し、ここから続けられます。原因は /log で確認できます。"),
    (llm::ENGINE_OUT_OF_MEMORY, "エンジンがメモリ不足で停止しました。会話はそのまま残っています。他のアプリを閉じてからもう一度入力すると、エンジンが再起動し、ここから続けられます。"),
    (llm::SERVER_BUSY, "サーバーが処理中か読み込み中のため、依頼を受け付けられませんでした。会話はそのまま残っています。少し待ってから、もう一度送ってください。"),
    (llm::KEY_REFUSED, "サーバーが API キーを受け付けませんでした。会話はそのまま残っています。設定でキーを確認してから、もう一度送ってください。"),
    (llm::NOT_FOUND, "サーバーにこのアドレスまたはモデルが見つかりません。会話はそのまま残っています。設定で URL とモデルを確認してください。"),
    (llm::CONTEXT_FULL, "この会話は要約してもモデルには長すぎます。会話はそのまま残っています。/new で新しいセッションを始めるか、/rewind で前のターンに戻ってください。"),
    (llm::MEMORY_FULL, "この長さの会話を処理するにはメモリが足りません。会話はそのまま残っています。他のアプリを閉じてもう一度送るか、/new で新しいセッションを始めてください。"),
    (llm::NOT_READY, "エンジンの準備がまだできていません。メッセージは残っています。準備ができたら、もう一度送ってください。"),
    (llm::UNFINISHED, "サーバーが回答を最後まで返しませんでした。会話はそのまま残っています。もう一度送ってください。"),
    (llm::UNREADABLE, "サーバーから読み取れない応答が届きました。会話はそのまま残っています。もう一度送ってください。"),
    (llm::BROKE_OFF, "回答が途中で切れました。続きを頼んでいます。"),
    (llm::SERVER_RESTARTING, "サーバーが再起動中です。依頼は保持されていて、準備ができ次第送られます（最長 10 分）。停止を押すと待つのをやめます。"),
    (llm::NO_CHECKPOINT, "要約を作れなかったため、いちばん古いターンを削除して圧縮します。"),
    (llm::START_FAILED, "エンジンが読み込み中に停止しました。原因は /log で確認できます。もう一度入力すると再試行します。"),
    (llm::START_OUT_OF_MEMORY, "エンジンが読み込み中にメモリ不足になりました。他のアプリを閉じてから、もう一度入力してください。"),
    // In front of the line the engine or a server said under one of these: the line itself is English, as it came.
    ("The engine said: ", "エンジンからの内容: "),
    ("The server said: ", "サーバーからの内容: "),
    ("the Codex CLI was not found: install it, then sign in with ChatGPT", "Codex CLI が見つかりません。インストールしてから ChatGPT でサインインしてください。"),
    ("codex has no stdin", "Codex を起動できませんでした。もう一度送ってください。"),
    ("codex has no stdout", "Codex を起動できませんでした。もう一度送ってください。"),
    ("the Codex app-server ended", "Codex が終了しました。会話はそのまま残っています。もう一度送ってください。"),
    ("the Codex app-server sent nothing for too long", "Codex から長い間応答がありません。会話はそのまま残っています。もう一度送ってください。"),
    ("the Codex app-server returned no thread", "Codex が処理を始められませんでした。会話はそのまま残っています。もう一度送ってください。"),
    ("the Codex app-server did not start", "Codex を起動できませんでした。会話はそのまま残っています。もう一度送ってください。"),
    ("the Codex turn ended with no answer", "Codex が回答せずに終了しました。会話はそのまま残っています。もう一度送ってください。"),
    ("Codex returned malformed structured output", "Codex から読み取れない回答が届きました。会話はそのまま残っています。もう一度送ってください。"),
    ("Codex returned tool_calls with no call", "Codex から読み取れない回答が届きました。会話はそのまま残っています。もう一度送ってください。"),
    ("Codex returned a tool call with no name", "Codex から読み取れない回答が届きました。会話はそのまま残っています。もう一度送ってください。"),
    ("Codex returned an answer of no known kind", "Codex から読み取れない回答が届きました。会話はそのまま残っています。もう一度送ってください。"),
    ("There is nothing to try again.", "やり直せるものがありません。"),
    ("This session has nothing to rewind.", "このセッションには巻き戻せるものがありません。"),
    ("That turn is gone.", "そのターンはもうありません。"),
    ("That part of the conversation was compacted: it cannot go back.", "その部分の会話は圧縮済みのため、戻せません。"),
    ("Session compacted: the earlier conversation is now a summary", "セッションを圧縮しました: これまでの会話を要約に置き換えました"),
    ("There is nothing to compact yet: the conversation is short.", "会話がまだ短いので、圧縮するものはありません。"),
    ("Session compacted: the oldest turns were dropped", "セッションを圧縮しました: いちばん古いターンを削除しました"),
    ("the engine stopped answering: /log shows why, and writing again tries once more", "エンジンの応答が止まりました。原因は /log で確認できます。もう一度入力すると再試行します。"),
    ("another Straydog is running on this PC (process {0}). Two on one GPU fight over its memory and the machine's, so this one was not started. Close it and restart the engine, or reach it as an OpenAI-compatible provider.", "この PC で別の Straydog が動いています (プロセス {0})。1 つの GPU で 2 つ動かすとメモリを奪い合うため、起動しませんでした。それを閉じてからエンジンを起動し直すか、OpenAI 互換の接続先として接続してください。"),
    ("port {0} on this PC is taken. Choose another port for the engine in settings.json, or close what holds it.", "この PC のポート {0} は使用中です。settings.json でエンジンの別のポートを選ぶか、使っているものを閉じてください。"),
    // Pictures.
    (images::NOT_A_PICTURE, "このファイルは添付できる画像ではありません。添付できるのは PNG、JPEG、WebP、GIF です。"),
    (images::DAMAGED, "この画像を読み取れません。ファイルが壊れているか、途中で切れています。"),
    (images::TOO_LARGE, "この画像は大きすぎて添付できません。上限は 32 MB、6400 万ピクセルです。"),
    (images::UNREADABLE_FILE, "このファイルを開けませんでした。"),
    (images::NOT_SAVED, "画像をセッションに保存できなかったため、何も送信していません。"),
    (llm::NO_VISION, "このモデルは画像を読めないため、画像を送信しませんでした。会話と入力した文章は残っています。画像を使うには、画像を読めるモデルを選んでください。この PC のモデルには、モデルの横にビジョンファイルが必要です。"),
    ("Add a picture to the next message: /attach file, or choose one", "次のメッセージに画像を添付: /attach ファイル、または選択"),
    ("Attach a picture", "画像を添付"),
    ("Choose pictures", "画像を選択"),
    ("Pictures", "画像"),
    ("The picture on the clipboard could not be read.", "クリップボードの画像を読み取れませんでした。"),
    ("Up to {0} pictures can go with one message.", "1 つのメッセージに添付できる画像は {0} 枚までです。"),
    ("File not found", "ファイルが見つかりません"),
    ("This picture cannot be shown here", "この画像はここに表示できません"),
    ("This picture cannot be opened here.", "この画像をここで開けません。"),
    ("{0} is no longer there.", "{0} はもうありません。"),
    ("This model on this PC cannot see pictures: it has no vision file. Not every model has one. If yours does, put its mmproj-*.gguf beside the model, in {0}, and start the engine again.", "この PC のモデルにはビジョンファイルがないため、画像を読めません。ビジョンファイルのないモデルもあります。お使いのモデルにある場合は、mmproj-*.gguf をモデルと同じ場所 ({0} の中) に置いて、エンジンを起動し直してください。"),
    // The transcript and its controls.
    ("{0} pictures", "画像 {0} 枚"),
    ("Show or hide the pictures the model looked at", "モデルが見た画像を表示する・しまう"),
    ("Delete this session", "このセッションを削除する"),
    ("Stopped\n", "停止しました\n"),
    ("Connecting…", "接続しています…"),
    ("Stopping…", "停止しています…"),
    ("Not sent: what you wrote is back in the box.", "送信しませんでした。入力した内容は入力欄に戻しました。"),
    ("No matches", "見つかりません"),
    ("There is no answer to copy yet.", "コピーできる回答がまだありません。"),
    ("The window is too narrow for the panel: make it wider.", "ウィンドウが狭くて右パネルを表示できません。広げてください。"),
    ("No session in this folder yet.", "このフォルダーのセッションはまだありません。"),
    ("Reload", "再読み込み"),
    ("Open in browser", "ブラウザーで開く"),
    ("Close the preview", "プレビューを閉じる"),
    ("Previous", "前へ"),
    ("Next", "次へ"),
    ("Move up", "上へ移動"),
    ("Move down", "下へ移動"),
    ("Edits to files in this folder", "このフォルダーのファイルの編集"),
    // What is wrong with what was typed.
    ("A connection needs a name.", "接続先には名前が必要です。"),
    ("{0} has no API key yet: paste one in Settings, under Connections. (It would come from the variable {1}, which is not set.)", "{0} の API キーがまだありません。設定の「接続先」で貼り付けてください。(環境変数 {1} から読むようになっていますが、設定されていません。)"),
    ("Windows did not keep the key (Credential Manager, error {0}). A policy on this PC may forbid saved passwords: under More, read it from an environment variable instead.", "Windows がキーを保存しませんでした (資格情報マネージャー、エラー {0})。この PC のポリシーがパスワードの保存を禁止している可能性があります。「詳細」から環境変数で読むようにしてください。"),
    // Settings and the engine.
    ("The best for this PC", "この PC に最適なもの"),
    ("Straydog looks at this machine and chooses", "Straydog がこのマシンを確認して選びます"),
    ("Recommended for this PC  ·  ", "おすすめ  ·  "),
    // The files of the folder, in the panel on the right.
    ("Overview", "概要"),
    ("Files", "ファイル"),
    ("Show the files of the folder in the panel on the right", "右のパネルにフォルダーのファイルを表示します"),
    ("Reading…", "読み込み中…"),
    ("Empty", "空"),
    ("{0} more…", "ほか {0} 件…"),
    ("This folder could not be read: {0}", "このフォルダーを読めません: {0}"),
    ("{0}, folder, {1}", "{0}、フォルダー、{1}"),
    ("expanded", "展開中"),
    ("collapsed", "折りたたみ中"),
    ("{0}, changed by this session: {1} lines added, {2} removed", "{0}、このセッションで変更: {1} 行追加、{2} 行削除"),
    ("Copy the path", "パスをコピー"),
    ("Mention in the message", "メッセージで参照する"),
    // The central timeline: what is going on now, where the work is heading, and the path the session took.
    ("Timeline", "タイムライン"),
    ("Heading to", "向かう先"),
    ("{0} earlier", "これより前 {0} 件"),
    ("The approved plan", "承認された計画"),
    ("The model's task list", "モデルのタスク一覧"),
    ("The model's latest thought", "モデルの直近の考え"),
    ("You", "あなた"),
    ("Idle", "待機中"),
    ("Waiting for background work", "バックグラウンドの作業を待っています"),
    ("Starting the turn", "ターンを始めています"),
    ("Waiting for the model's first words", "モデルの最初の応答を待っています"),
    ("Writing the arguments of {0}: {1}", "{0} の引数を書いています: {1}"),
    ("Writing a call", "呼び出しを書いています"),
    ("Writing the answer", "回答を書いています"),
    ("Checking the calls", "呼び出しを確認しています"),
    ("Running {0}", "{0} を実行中"),
    ("Sending the results to the model", "結果をモデルに渡しています"),
    ("Retrying the request: {0}", "応答をやり直しています: {0}"),
    ("Waiting for your approval: {0}", "承認待ち: {0}"),
    ("Waiting for your answer", "回答待ち"),
    ("Waiting for you to review a plan", "計画の確認待ち"),
    ("the connection broke", "接続が切れた"),
    ("the conversation was too long", "会話が長すぎた"),
    ("the answer was empty", "回答が空だった"),
    ("the server was restarting", "サーバーが再起動中だった"),
    ("Nothing has happened in this session yet.", "このセッションでは、まだ何も起きていません。"),
    // The band of a turn's time, and what its colours are.
    ("Waiting (queue, network)", "待ち(順番・通信)"),
    ("Setting another conversation aside", "別の会話の退避"),
    ("Growing the K/V", "K/V の拡張"),
    ("Reading it all again", "最初から読み直し"),
    ("Writing", "書く"),
    ("Thinking and writing", "思考と生成(内訳なし)"),
    ("Calls", "呼び出し"),
    ("Failed calls", "失敗した呼び出し"),
    ("Waiting for you", "あなたの応答待ち"),
    ("Dogmind's own steps", "Dogmind の手順"),
    // What the server says of a request, by name.
    ("Tokens read", "読んだトークン"),
    ("Reading speed (tokens per second)", "読み込みの速さ (毎秒トークン数)"),
    ("Bytes read from the drive while reading", "読み込み中にドライブから読んだバイト数"),
    ("To the first words", "最初の文字まで"),
    ("Going on from what it kept", "保存した状態からの再開"),
    ("Keeping where to go on from", "再開用の状態の保存"),
    ("Turning the prompt into tokens", "プロンプトのトークン化"),
    ("Time writing", "生成の時間"),
    ("Passes while writing", "生成のパス数"),
    ("Tokens through those passes", "パスで処理したトークン"),
    ("Tokens written", "生成したトークン"),
    ("Tokens that matched what it had", "保存と一致したトークン"),
    ("Drafted tokens", "下書きのトークン"),
    ("Drafted tokens accepted", "採用された下書きのトークン"),
    ("The engine's own drafts", "エンジン自身の下書きの回数"),
    ("Tokens the engine drafted", "エンジンが下書きしたトークン"),
    ("Of those, accepted", "そのうち採用"),
    ("the conversation it had open", "開いていた会話"),
    ("the system prompt it kept", "保存したシステムプロンプト"),
    ("the system prompt before the last", "一つ前のシステムプロンプト"),
    ("the start of this turn", "このターンの始め"),
    ("the turn before", "前のターン"),
    ("a beginning it kept", "保存した冒頭"),
    ("a point it kept in the last step", "直前の手順で保存した位置"),
    ("a point it kept partway through a reply", "返答の途中で保存した位置"),
    ("the point it kept before the last", "一つ前に保存した位置"),
    ("nothing: it read it all", "なし(すべて読み直し)"),
    ("Reading the session…", "セッションを読み込んでいます…"),
    ("The session could not be read: {0}", "セッションを読み込めませんでした: {0}"),
    ("Its request is no longer in the conversation", "この依頼は会話に残っていません"),
    ("This turn's request", "このターンの依頼"),
    ("Woken by background work", "バックグラウンドの作業で再開"),
    ("Running", "実行中"),
    ("Failed", "失敗"),
    ("Stopped", "停止"),
    ("Interrupted", "中断"),
    ("{0} ms", "{0} ミリ秒"),
    ("from its thinking", "考えから"),
    ("from the call", "呼び出しから推定"),
    ("A step with no words and no calls", "言葉も呼び出しもないステップ"),
    ("Started", "開始"),
    ("running", "実行中"),
    ("did not run", "実行されず"),
    ("Result", "結果"),
    ("Exit code", "終了コード"),
    ("Waited for you", "あなたの応答を待った時間"),
    ("Its steps are kept in", "ステップの保存先"),
    ("What the helper did", "ヘルパーがしたこと"),
    ("Search the timeline", "タイムラインを検索"),
    ("{0} to {1} of the turn", "{0} 〜 {1} を表示中"),
    ("Show all of it", "全体を表示"),
    ("What the server says ({0} more)", "サーバーの報告(ほか {0} 件)"),
    ("A program runs: {0}, call {1}: {2}", "プログラムを実行中: {0}({1} 回目の呼び出し: {2})"),
    ("Arguments", "引数"),
    ("Working directory (optional)", "作業フォルダー（省略可）"),
    ("Output", "出力"),
    ("Timed out", "時間切れ"),
    ("You declined", "却下しました"),
    ("Blocked by Dogmind", "Dogmind が拒否"),
    ("Changes disabled for this turn", "このターンでは変更不可"),
    ("Time to the first word", "最初の応答までの時間"),
    ("Total time", "合計時間"),
    ("Prompt", "プロンプト"),
    ("Cached", "キャッシュ"),
    ("Written", "生成"),
    ("Speed", "速度"),
    ("{0} tokens per second", "毎秒 {0} token"),
    ("Ended", "終了"),
    ("Thought", "考え"),
    ("Said", "発言"),
    ("Request", "リクエスト"),
    ("What the server says", "サーバーの報告"),
    ("Reading the prompt", "プロンプトの読み込み"),
    ("To the first token", "最初のトークンまで"),
    ("The request", "リクエスト全体"),
    ("Writing speed (tokens per second)", "生成速度 (毎秒トークン数)"),
    ("Tokens it already had", "すでに持っていたトークン"),
    ("Went on from", "続きの元"),
    ("yes", "はい"),
    ("no", "いいえ"),
    ("Warm-up finished", "ウォームアップが完了しました"),
    ("the server could not be reached", "サーバーに接続できませんでした"),
    ("It finished", "終わりました"),
    ("It asked for calls", "呼び出しを求めました"),
    ("It ran out of room and was cut off", "長さの上限で途中で切れました"),
    ("You stopped it", "あなたが停止しました"),
    ("It failed: {0}", "失敗しました: {0}"),
    ("Dogmind stopped it: {0}", "Dogmind が止めました: {0}"),
    ("Made the conversation shorter: {0}", "会話を短くしました: {0}"),
    ("Could not make the conversation shorter", "会話を短くできませんでした"),
    ("Asked the model again: {0}", "モデルにもう一度送りました: {0}"),
    ("Asked you about {0}: {1}", "{0} について確認しました: {1}"),
    ("The turn failed: {0}", "ターンが失敗しました: {0}"),
    ("summed up", "要約"),
    ("summed up from its thinking", "考えから要約"),
    ("summed up, old results dropped", "要約し、古い結果を削除"),
    ("old results dropped", "古い結果を削除"),
    ("the oldest messages dropped", "いちばん古いメッセージを削除"),
    ("not finished", "未完了"),
    ("Stopped a draft that went on too long", "長引いた下書きを止めました"),
    ("Asked the model to go on", "モデルに続けるよう伝えました"),
    ("Calls were cut off by a broken connection", "接続が切れて呼び出しが途切れました"),
    ("Told the model how much it has written", "ここまでの生成量をモデルに伝えました"),
    ("Told the model its code had not been checked", "コードが未確認であることをモデルに伝えました"),
    ("Pointed out letters Japanese is not written with", "日本語で使わない文字を指摘しました"),
    ("Kept the turn from changing anything", "このターンでの変更を止めました"),
    ("Waited for the server to restart", "サーバーの再起動を待ちました"),
    ("Kept a file write that was cut off, to go on from", "途中で切れたファイルの書き込みを残し、続きから書かせました"),
    ("Stopped a helper", "サブエージェントを止めました"),
    ("Told a helper it had looked enough", "サブエージェントに十分見たと伝えました"),
    ("Noted a call repeated", "呼び出しの繰り返しを伝えました"),
    ("approved", "承認"),
    ("approved for good", "常に許可"),
    ("declined", "却下"),
    ("stopped", "停止"),
    ("the window closed", "ウィンドウが閉じた"),
    ("calls failed in a row", "呼び出しが続けて失敗した"),
    ("the same call was made again and again", "同じ呼び出しが繰り返された"),
    ("the answer was cut off", "回答が途中で切れた"),
    ("too many steps", "ステップが多すぎた"),
    ("the answer did not finish", "回答が終わらなかった"),
    ("the conversation is too long", "会話が長すぎる"),
    ("the server went away", "サーバーが停止した"),
    ("the server refused the request", "サーバーが依頼を受け付けなかった"),
    ("the server was busy", "サーバーが処理中だった"),
    ("the server was not ready", "サーバーの準備ができていなかった"),
    ("the model cannot read pictures", "モデルが画像を読めない"),
    ("the model gave no answer", "モデルが回答しなかった"),
    ("the server answered with an error", "サーバーがエラーを返した"),
    // The central terminal.
    ("Terminal", "ターミナル"),
    ("New terminal", "新しいターミナル"),
    ("Close the terminal", "ターミナルを閉じる"),
    ("Open the terminal under the conversation", "会話の下にターミナルを開きます"),
    ("Show or hide the terminal", "ターミナルの表示を切り替える"),
    ("Getting the folder ready for commands…", "フォルダーをコマンド用に準備しています…"),
    ("Exited with code {0}", "終了コード {0} で終了しました"),
    ("Exited with code 0x{0}", "終了コード 0x{0} で終了しました"),
    ("{0} terminals are open: close one to open another.", "ターミナルが {0} 個開いています。新しく開くには、どれかを閉じてください。"),
    ("No shell was found on this PC.", "この PC にシェルが見つかりません。"),
    ("The shell could not be started: {0}", "シェルを起動できませんでした: {0}"),
    ("PowerShell 7", "PowerShell 7"),
    ("Windows PowerShell", "Windows PowerShell"),
    ("Command Prompt", "コマンド プロンプト"),
    ("Git Bash", "Git Bash"),
    ("Export this conversation as Markdown or JSON: /export [json]", "この会話を Markdown または JSON で書き出す: /export [json]"),
    ("There is no saved conversation to export yet.", "書き出せる保存済みの会話がまだありません。"),
    ("Conversation exported to {0}.", "会話を {0} に書き出しました。"),
    ("Lock encrypted conversations now", "暗号化された会話を今すぐロックする"),
    ("Conversations are not encrypted.", "会話は暗号化されていません。"),
    ("Wait until the current turn finishes before locking.", "現在の応答が終わってからロックしてください。"),
];

pub const HELP_JA: &str = "# はじめに
やってほしいことを書いて Enter で送信します。変更の前にモデルが確認します。
別のセッションを開いても、元のセッションは作業を続けます。

/\tコマンド
@\tこのフォルダーのファイル
Ctrl+V\t画像やファイル

# キー操作
Enter\t送信 (作業中なら次のステップの前に)
Ctrl+Enter\t作業中なら、終わってから送信
Shift+Enter\t改行
Esc\t停止、却下、閉じる
Ctrl+K\tコマンド (どこからでも)
Ctrl+/\tこのキー一覧
Ctrl+N\t新しいセッション
Ctrl+Tab\t次のセッション
Ctrl+1 から 9\tサイドバーのそのセッション
Ctrl+,\t設定
Ctrl+Shift+C\t最後の回答をコピー
Ctrl+B\t右側のパネル
Ctrl+`\t下に新しいターミナル
F6\tターミナルから出て、メッセージ欄へ
Ctrl+F\tこの会話を検索
Ctrl+Shift+F\t全セッションを検索
F2\tこのセッションに名前を付ける (ターミナルのタブにキーがあるときは、そのタブ)
Y / A / N\t承認、常に許可、却下
N / P\t次と前の変更 (変更の画面で)

# コマンド
{commands}

# 確認のタイミング
計画のみは何も変更しません。毎回確認は、そのたびに確認します。編集を許可は、ファイルの変更を確認なしで行います。自動はコマンドも実行しますが、高リスクのもの、フォルダーの外のもの、ネットワークを使うものは実行しません。
常に許可は、このフォルダーのルールを保存します。上のものには及びません。ルールの一覧は設定にあります。
コマンドが書き込めるのはセッションのフォルダーの中だけで、承認しない限りネットワークは使えません。

# 戻る
/rewind は前のターンの最初に戻ります。ファイル、会話、またはその両方を選べます。戻せるのはエージェント自身の編集だけです。上書きされる内容は先に保存されます。

# その他
貼り付けたキーは Windows の資格情報マネージャーにだけ保存します。
画像: クリップのボタン、/attach、貼り付け、ドロップ。PNG、JPEG、WebP、GIF。
スキル: プロジェクトとホームの .claude/skills、.agents/skills、.codex/skills、.dogmind/skills。/スキル名 で始めます。
MCP サーバー: 設定 > ツール で追加・変更・削除できます (プログラム、またはサーバーの URL)。自分で追加したプログラムの返す内容は信頼します (そこでオフにできます)。URL のサーバーの返す内容は、オンにしたときだけ信頼します。呼び出しのたびに確認し、常に許可はそのセッションの間、そのツールに効きます。
Web: 返ってきた内容はデータとして扱い、会話に入ると以後のコマンドはすべて確認します。
カスタム指示 (設定) は全セッション共通、DOGMIND.md はそのプロジェクト用です。/init でモデルに書かせることもできます。
ターミナル: 下のパネルの「ターミナル」は、あなた自身のシェルです。コマンドはエージェントの権限とは別に、あなた自身の権限で動き、そこに表示される内容はモデルには送られません。キーはすべてシェルに渡ります。Ctrl+C は選択があるときはコピー、ないときは実行中のものを止め、Ctrl+V は貼り付けです。
";

#[cfg(test)]
mod tests {
    use super::*;

    /// Every `t("...")` and `tf("...")` written in the code, as the text of its source.
    fn words_in(source: &str) -> Vec<String> {
        let mut found = Vec::new();
        for opening in ["t(\"", "tf(\""] {
            let mut rest = source;
            while let Some(at) = rest.find(opening) {
                let before = rest[..at].chars().last();
                rest = &rest[at + opening.len()..];
                if before.is_some_and(|letter| letter.is_alphanumeric() || letter == '_') {
                    continue;
                }
                let mut escaped = false;
                let end = rest.char_indices().find(|(_, letter)| {
                    let closes = *letter == '"' && !escaped;
                    escaped = *letter == '\\' && !escaped;
                    closes
                });
                if let Some((end, _)) = end {
                    found.push(rest[..end].replace("\\r", "\r").replace("\\n", "\n").replace("\\\"", "\"").replace("\\\\", "\\"));
                }
            }
        }
        found
    }

    #[test]
    fn no_setting_speaks_in_the_program_s_own_terms() {
        for (english, japanese) in JA {
            for word in ["env:NAME", "base URL", "VRAM", "GiB"] {
                assert!(!english.contains(word) && !japanese.contains(word), "{english}");
            }
        }
    }

    #[test]
    fn everything_the_code_asks_for_has_its_japanese() {
        let table: HashMap<&str, &str> = JA.iter().copied().collect();
        let mut missing = Vec::new();
        for source in [include_str!("ui.rs"), include_str!("engine.rs"), include_str!("drafter.rs"), include_str!("lora.rs"), include_str!("settings.rs"), include_str!("toolrun.rs"), include_str!("attach.rs"), include_str!("preview.rs"), include_str!("cards.rs"), include_str!("trajectory.rs"), include_str!("files.rs"), include_str!("ui/files_panel.rs"), include_str!("ui/tasks_panel.rs"), include_str!("ui/term_panel.rs"), include_str!("ui/timeline_view.rs"), include_str!("timeline_rows.rs")] {
            for words in words_in(source) {
                if !table.contains_key(words.as_str()) {
                    missing.push(words);
                }
            }
        }
        assert!(missing.is_empty(), "no Japanese for {missing:#?}");
    }

    /// Every reason the gate gives, made from its template with something in each place, is in Japanese with those things put back, and in English as it was.
    #[test]
    fn every_reason_the_gate_gives_has_its_japanese_with_what_varies_put_back() {
        for template in dogmind_agent::safety::REASONS {
            let places = (0..4).filter(|at| template.contains(&format!("{{{at}}}"))).count();
            let values: Vec<String> = (0..places).map(|at| format!("v{at}-C:/x/y")).collect();
            let parts: Vec<&str> = values.iter().map(String::as_str).collect();
            let english = dogmind_agent::safety::reason_of(template, &parts);
            let japanese = reason_in(&english, true);
            assert_ne!(japanese, english, "{template}");
            assert!(values.iter().all(|value| japanese.contains(value)) && !japanese.contains('{'), "{template}: {japanese}");
            assert_eq!(reason_in(&english, false), english);
        }
        // (several reasons of a command, joined as the gate joins them)
        let both = format!("{}; {}", dogmind_agent::safety::reason_of(dogmind_agent::safety::REASON_PLANTED, &["npm", "npm.exe"]), dogmind_agent::safety::REASON_NETWORK);
        let said = reason_in(&both, true);
        assert!(said.contains("npm.exe") && said.contains("ネットワーク") && !said.contains("this "), "{said}");
    }

    /// The reason the gate gives for a command that gets the network, as the card for a Japanese window shows it.
    #[test]
    fn the_network_reason_shows_in_japanese_on_a_card_for_a_japanese_window() {
        use dogmind_agent::safety::{Gate, Verdict};
        let gate = Gate::new();
        let Verdict::Ask { reason: Some(reason), .. } = gate.check("execute_command", &serde_json::json!({"command": "curl https://example.com", "network": true}), std::path::Path::new("C:/work")) else { panic!("asked, with a reason") };
        assert_eq!(reason, "this command gets the network");
        assert_eq!(reason_in(&reason, true), "このコマンドはネットワークを使います");
        assert_eq!(reason_in(&reason, false), reason);
    }

    #[test]
    fn what_a_person_reads_when_a_provider_fails_is_all_in_japanese() {
        let table: HashMap<&str, &str> = JA.iter().copied().collect();
        for words in llm::WORDS.into_iter().chain(images::WORDS).chain(conversation_key::WORDS).chain(dogmind_agent::read_folders::WORDS).chain(dogmind_agent::workspace_grants::WORDS).chain(dogmind_agent::background::WORDS) {
            assert!(table.contains_key(words), "{words}");
        }
        assert!(table.contains_key(crate::settings::VARIABLE_NAME_ONLY));
        assert!(table.contains_key(dogmind_agent::mcp::NOT_FOUND));
        for template in dogmind_agent::safety::REASONS {
            assert!(table.contains_key(template), "no Japanese for the reason: {template}");
        }
        assert!(table.contains_key(crate::settings::NAME_HOLDS_A_KEY) && table.contains_key(crate::settings::ADDRESS_HOLDS_A_KEY));
        assert!(table.contains_key("Connecting…"), "said by a word kept elsewhere");
        for opening in llm::OPENINGS {
            assert!(NOTICES.iter().any(|(english, _)| *english == opening), "{opening}");
        }
        let shown = in_japanese(&llm::for_the_engine(llm::SERVER_GONE));
        assert!(shown.contains("再起動") && shown.contains("会話はそのまま残っています"), "{shown}");
        let shown = in_japanese(&llm::for_the_engine(llm::SERVER_OUT_OF_MEMORY));
        assert!(shown.contains("メモリ不足") && shown.contains("再起動"), "{shown}");
        assert!(!in_japanese(llm::SERVER_GONE).contains("再起動"), "another machine's server is not this app's to start");
    }

    /// The server's own line is the server's English, under the app's sentence in the person's language, with the words that say whose it is.
    #[test]
    fn a_line_the_server_said_stays_english_under_the_sentence_in_the_persons_language() {
        let said = "Straydog's worker exited (exit code 0xC0000017 STATUS_NO_MEMORY: out of memory)";
        let text = llm::with_line(llm::SERVER_OUT_OF_MEMORY, said);
        let (words, line) = failure_parts_in(&text, true, true);
        assert!(words.contains("メモリ不足") && words.contains("再起動") && !words.contains("Straydog") && !words.contains('\n'), "{words}");
        assert_eq!(line, Some(format!("エンジンからの内容: {said}")));
        let (words, line) = failure_parts_in(&text, true, false);
        assert_eq!((words.as_str(), line), (llm::ENGINE_OUT_OF_MEMORY, Some(format!("The engine said: {said}"))));
        // (a server on another machine: its words, not the engine's)
        let (words, line) = failure_parts_in(&text, false, true);
        assert!(words.contains("サーバーがメモリ不足") && !words.contains("再起動"), "{words}");
        assert_eq!(line, Some(format!("サーバーからの内容: {said}")));
        let (words, line) = failure_parts_in(&text, false, false);
        assert_eq!((words.as_str(), line), (llm::SERVER_OUT_OF_MEMORY, Some(format!("The server said: {said}"))));
        // With nothing the server said, only the sentence.
        assert_eq!(failure_parts_in(llm::SERVER_GONE, true, false), (llm::ENGINE_GONE.to_string(), None));
        assert_eq!(failure_parts_in(llm::SERVER_GONE, true, true).1, None);
        // Every sentence that can have a line keeps its Japanese with one.
        for words in llm::WORDS {
            let (japanese, line) = failure_parts_in(&format!("{words}\nline"), false, true);
            assert_eq!((japanese, line), (in_japanese(words), Some("サーバーからの内容: line".to_string())), "{words}");
        }
        // The sentence and the line in one text, for what shows them as one.
        assert_eq!(notice_in(&text, false), format!("{}\n{said}", llm::SERVER_OUT_OF_MEMORY));
        assert_eq!(notice_in(&text, true), format!("{}\n{said}", in_japanese(llm::SERVER_OUT_OF_MEMORY)));
    }

    #[test]
    fn a_detail_keeps_its_words_and_loses_the_system_code() {
        let shown = without_system_code(&in_japanese("the session could not be saved: C:\\a.jsonl: アクセスが拒否されました。 (os error 5)"));
        assert_eq!(shown, "セッションを保存できませんでした: C:\\a.jsonl: アクセスが拒否されました。");
        assert_eq!(without_system_code("a (os error 1) b (os error 2)"), "a b");
        assert_eq!(without_system_code("no such thing (os error"), "no such thing (os error");
    }

    #[test]
    fn a_number_in_the_agents_words_finds_its_place() {
        assert_eq!(in_japanese("stopped after 300 iterations"), "300 回繰り返したところで止めました。もう一度送ると続けられます。");
        assert_eq!(in_japanese("18 tool calls failed in this turn: stopped so that you can look"), "このターンでツール呼び出しが 18 回失敗したため、確認できるように止めました。");
        assert_eq!(in_japanese("Session compacted: old tool outputs shortened by 12 KB"), "セッションを圧縮しました: 古いツール出力を 12 KB 短くしました");
        assert_eq!(in_japanese("Session compacted: every tool output, the newest too, shortened by 30 KB, as nothing else would fit"), "セッションを圧縮しました: ほかに減らせるものがないため、最新のものも含めてツール出力を 30 KB 短くしました");
        assert_eq!(in_japanese("words no table has"), "words no table has");
    }

    #[test]
    fn the_reasons_an_address_asks_are_in_japanese() {
        for reason in ["this address is not from your messages, a search or a page, and an address can carry data out", "web content is in this conversation, and an address can carry data out in its path"] {
            assert_ne!(in_japanese(reason), reason);
        }
    }

    #[test]
    fn a_translation_holds_the_same_values_as_its_english() {
        for (english, japanese) in JA {
            for at in 0..8 {
                let mark = format!("{{{at}}}");
                assert_eq!(english.matches(&mark).count(), japanese.matches(&mark).count(), "{english}");
            }
        }
    }

    #[test]
    fn no_word_is_in_the_table_twice() {
        let mut seen = std::collections::HashSet::new();
        for (english, _) in JA {
            assert!(seen.insert(*english), "{english}");
        }
    }

    #[test]
    fn values_go_where_the_language_wants_them() {
        assert_eq!(tf("{1} / {0}", &[&1, &"b"]), "b / 1");
        assert_eq!(tf("no value", &[]), "no value");
        assert_eq!(tf("{1} / {0} / {0}", &[&"Unity {1}", &"offline"]), "offline / Unity {1} / Unity {1}");
        assert_eq!(tf("{00} {+1} {9} {{0}}", &[&"x", &"y"]), "{00} {+1} {9} {x}");
    }

    #[test]
    fn a_servers_name_stays_literal_in_its_startup_error_in_either_language() {
        let template = "{0} did not start: {1}";
        let values = ["Unity {1}", "offline"];
        assert_eq!(dogmind_agent::fill_template(template, &values), "Unity {1} did not start: offline");
        assert_eq!(dogmind_agent::fill_template(japanese()[template], &values), "Unity {1} を起動できませんでした: offline");
    }

    #[test]
    fn the_system_decides_only_when_asked_to() {
        assert!(resolves_to_japanese("ja", false));
        assert!(!resolves_to_japanese("en", true));
        assert!(resolves_to_japanese("system", true));
        assert!(!resolves_to_japanese("system", false));
    }
}
