//! chronotope の HTTP Agent API を、別のプログラムの中で動かすためのライブラリ。
//!
//! CLI（`chronotope serve`）も同じ [`http`] を使う。別の chronotope との会話履歴の同期は [`sync`] にある。

pub mod http;
pub mod sync;
