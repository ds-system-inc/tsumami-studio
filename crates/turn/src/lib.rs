//! STUN・TURN.
//!
//! - [`proto`]: STUN・TURN のメッセージの組み立てと読み取り、長期認証、TURN の REST API の認証情報.
//!   アプリの TURN クライアント(`tsumami-transport` の `turn`)とサーバーで共有する
//! - `server`(feature `server`): 補助サーバー(`tsumami-server`)の TURN サーバー. 仕組みは docs/11-server.md

pub mod proto;
#[cfg(feature = "server")]
pub mod server;
