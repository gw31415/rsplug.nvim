use core::fmt;
use std::{
    borrow::{Borrow, Cow},
    cmp::Ordering,
    collections::BTreeSet,
    ops::{BitAnd, BitAndAssign},
    str::FromStr,
    sync::Arc,
};

use once_cell::sync::Lazy;
use regex::Regex;
use sailfish::runtime::Render;
use serde_with::DeserializeFromStr;

/// Startプラグインとするか、Optプラグインとするか
#[derive(PartialEq, Eq, Clone, Hash, Debug, serde::Serialize, serde::Deserialize)]
pub enum LazyType {
    /// Startプラグイン。起動時に読み込まれる。
    Start,
    /// Optプラグイン。読み込みのタイミングがある。
    Opt(BTreeSet<LoadEvent>),
}

impl LazyType {
    #[inline]
    /// Startプラグインかどうかを判定する。
    pub fn is_start(&self) -> bool {
        matches!(self, LazyType::Start)
    }
}

impl PartialOrd for LazyType {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for LazyType {
    fn cmp(&self, other: &Self) -> Ordering {
        if let (LazyType::Start, LazyType::Start) = (self, other) {
            return Ordering::Equal;
        }
        if let (LazyType::Opt(l_opt), LazyType::Opt(r_opt)) = (self, other) {
            let len_cmp = l_opt.len().cmp(&r_opt.len());
            if len_cmp != Ordering::Equal {
                return len_cmp;
            }

            return l_opt.iter().cmp(r_opt.iter());
        }

        if let LazyType::Start = self {
            Ordering::Less
        } else {
            Ordering::Greater
        }
    }
}

impl<'a> From<&'a LazyType> for Cow<'a, LazyType> {
    fn from(val: &'a LazyType) -> Self {
        Cow::Borrowed(val)
    }
}

impl From<LazyType> for Cow<'_, LazyType> {
    fn from(value: LazyType) -> Self {
        Cow::Owned(value)
    }
}

impl<'a, Rhs: Into<Cow<'a, LazyType>>> BitAndAssign<Rhs> for LazyType {
    fn bitand_assign(&mut self, rhs: Rhs) {
        let rhs: Cow<'a, LazyType> = rhs.into();
        if let LazyType::Opt(events) = self {
            if let LazyType::Opt(events_rhs) = rhs.borrow() {
                events.extend(events_rhs.iter().cloned());
            } else {
                *self = rhs.into_owned();
            }
        }
    }
}

impl<'a, Rhs: Into<Cow<'a, LazyType>>> BitAnd<Rhs> for LazyType {
    type Output = Self;
    fn bitand(mut self, rhs: Rhs) -> Self::Output {
        self &= rhs;
        self
    }
}

impl BitAndAssign<LoadEvent> for LazyType {
    fn bitand_assign(&mut self, rhs: LoadEvent) {
        if let LazyType::Opt(events) = self {
            events.insert(rhs);
        }
    }
}

/// Optプラグインの読み込みイベントを表す。
#[derive(
    Hash, Clone, PartialOrd, Ord, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize,
)]
pub enum LoadEvent {
    /// Vim の自動コマンドイベント。
    Autocmd(Autocmd),
    /// Vimのユーザーコマンド
    UserCmd(UserCmd),
    /// 起動ファイルタイプ
    FileType(FileType),
    /// Vim function の呼び出し
    VimFunc(VimFunc),
    /// 指定プラグインの読み込み直後
    OnSource(String),
    /// Luaモジュールの読み込み
    LuaModule(LuaModule),
    /// on_map のキーパターン
    OnMap(super::KeyPattern),
}

/// Vimの自動コマンドの文字列を表す型。
///
/// `"Event"` か `"Event pattern"`（空白区切り）。パターンは `nvim_create_autocmd` の
/// `pattern` にそのまま渡す（`BufReadCmd goda-filer://*` など。#85）。内部では
/// 空白を1つに正規化した文字列を保持し、生成 Lua のキーにもこれを使う。
#[derive(
    Hash, Clone, PartialOrd, Ord, PartialEq, Eq, DeserializeFromStr, Debug, serde::Serialize,
)]
pub struct Autocmd(Arc<String>);

impl Autocmd {
    /// イベント名。
    pub fn event(&self) -> &str {
        self.0.split_once(' ').map_or(self.0.as_str(), |(ev, _)| ev)
    }

    /// autocmd パターン（指定されていれば）。
    pub fn pattern(&self) -> Option<&str> {
        self.0.split_once(' ').map(|(_, pat)| pat)
    }
}

impl FromStr for Autocmd {
    type Err = &'static str;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        static EVENT_REGEX: Lazy<Regex> = Lazy::new(|| Regex::new(r"^[^\p{C}\p{Z}*]+$").unwrap());
        static PATTERN_REGEX: Lazy<Regex> = Lazy::new(|| Regex::new(r"^[^\p{C}\p{Z}]+$").unwrap());
        const ERR: &str = "Autocmd must be an event name optionally followed by one space-separated pattern; \
            the event must not contain control characters, spaces, or asterisks, \
            and the pattern must not contain control characters or spaces";
        if s.trim() != s {
            return Err(ERR);
        }
        let parts: Vec<&str> = s.split(' ').filter(|part| !part.is_empty()).collect();
        match parts.as_slice() {
            [event] if EVENT_REGEX.is_match(event) => Ok(Autocmd(Arc::new(event.to_string()))),
            [event, pattern] if EVENT_REGEX.is_match(event) && PATTERN_REGEX.is_match(pattern) => {
                Ok(Autocmd(Arc::new(format!("{event} {pattern}"))))
            }
            _ => Err(ERR),
        }
    }
}

impl Render for Autocmd {
    fn render(&self, b: &mut sailfish::runtime::Buffer) -> Result<(), sailfish::RenderError> {
        self.0.render(b)
    }
}

impl fmt::Display for Autocmd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Vimのユーザーコマンドの文字列を表す型。
#[derive(
    Hash, Clone, PartialOrd, Ord, PartialEq, Eq, DeserializeFromStr, Debug, serde::Serialize,
)]
pub struct UserCmd(Arc<String>);

impl FromStr for UserCmd {
    type Err = &'static str;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut chars = s.chars();
        if s.is_empty() {
            return Err("UserCmd must not be empty");
        }
        if !chars.next().unwrap().is_ascii_uppercase() {
            return Err("User command must start with an ascii uppercase letter");
        }

        if chars.all(|c| c.is_ascii_alphabetic()) {
            Ok(UserCmd(Arc::new(s.to_string())))
        } else {
            Err("UserCmd must consist of ascii alphabetic letters only")
        }
    }
}

impl Render for UserCmd {
    fn render(&self, b: &mut sailfish::runtime::Buffer) -> Result<(), sailfish::RenderError> {
        self.0.render(b)
    }
}

impl fmt::Display for UserCmd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Vim function の文字列を表す型。
#[derive(
    Hash, Clone, PartialOrd, Ord, PartialEq, Eq, DeserializeFromStr, Debug, serde::Serialize,
)]
pub struct VimFunc(Arc<String>);

impl VimFunc {
    /// autoload 関数(名前に `#` を含む)かどうか。
    /// autoload 関数は任意のスクリプトで `function!` 定義すると E746 になるため、
    /// `on_func` では `FuncUndefined` で遅延させる必要がある。
    pub fn is_autoload(&self) -> bool {
        self.0.contains('#')
    }
}

impl FromStr for VimFunc {
    type Err = &'static str;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        static FUNC_REGEX: Lazy<Regex> =
            Lazy::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_#]*$").unwrap());
        if FUNC_REGEX.is_match(s) {
            Ok(VimFunc(Arc::new(s.to_string())))
        } else {
            Err(
                "Vim function name must start with an alphabetic character or underscore and contain only alphanumerics, underscores, or #",
            )
        }
    }
}

impl Render for VimFunc {
    fn render(&self, b: &mut sailfish::runtime::Buffer) -> Result<(), sailfish::RenderError> {
        self.0.render(b)
    }
}

impl fmt::Display for VimFunc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Vimのファイルタイプの文字列を表す型。
#[derive(
    Hash, Clone, PartialOrd, Ord, PartialEq, Eq, DeserializeFromStr, Debug, serde::Serialize,
)]
pub struct FileType(Arc<String>);

impl FromStr for FileType {
    type Err = &'static str;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
        {
            Ok(FileType(Arc::new(s.to_string())))
        } else {
            Err(
                "FileType must consist of ascii alphanumeric characters, underscores, hyphens, or dots",
            )
        }
    }
}

impl Render for FileType {
    fn render(&self, b: &mut sailfish::runtime::Buffer) -> Result<(), sailfish::RenderError> {
        self.0.render(b)
    }
}

impl fmt::Display for FileType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Vimのユーザーコマンドの文字列を表す型。
#[derive(
    Hash, Clone, PartialOrd, Ord, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize,
)]
pub struct LuaModule(pub(super) Arc<String>);

// impl FromStr for LuaModule {
//     type Err = &'static str;
//     fn from_str(s: &str) -> Result<Self, Self::Err> {
//         if s.chars()
//             .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
//         {
//             Ok(LuaModule(Arc::new(s.to_string())))
//         } else {
//             Err(
//                 "LuaModulemust consist of ascii alphanumeric characters, underscores, or hyphens",
//             )
//         }
//     }
// }

impl Render for LuaModule {
    fn render(&self, b: &mut sailfish::runtime::Buffer) -> Result<(), sailfish::RenderError> {
        self.0.render(b)
    }
}

impl fmt::Display for LuaModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
