//! 文字列の小さな処理(相手・外から届いた文字列を切る、ファイル名にする).

/// 先頭の n 文字(バイトではなく文字で切るので、相手が送ってきた文字列でも途中で切れない)
pub fn prefix(s: &str, n: usize) -> &str {
    s.char_indices().nth(n).map_or(s, |(i, _)| &s[..i])
}

/// ファイル・フォルダの名前にできる形(英数字・`-`・`_` だけ. ほかは `_`)
pub fn safe_name(s: &str) -> String {
    not_reserved(s.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect())
}

/// Windows で装置を指す名前(CON・NUL・COM1 など. 拡張子が付いても同じ)なら、先頭に `_` を付ける.
/// 相手が送ってきた名前でファイルを作るので、どの OS でも同じにする
pub fn not_reserved(s: String) -> String {
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit()
            && stem.as_bytes()[3] != b'0');
    if reserved { format!("_{s}") } else { s }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 文字で切る() {
        assert_eq!(prefix("あいうえお", 2), "あい");
        assert_eq!(prefix("ab", 8), "ab");
        assert_eq!(safe_name(prefix("../../x", 8)), "______x");
    }

    #[test]
    fn windows_の予約名() {
        assert_eq!(safe_name("con"), "_con");
        assert_eq!(safe_name("COM1"), "_COM1");
        assert_eq!(safe_name("COM0"), "COM0");
        assert_eq!(safe_name("console"), "console");
        assert_eq!(not_reserved("nul.wav".into()), "_nul.wav");
        assert_eq!(not_reserved("lpt9.tar.gz".into()), "_lpt9.tar.gz");
    }
}
