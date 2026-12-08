//! シーンの切り替え(トランジション). 前のシーンと次のシーンの画を混ぜる比率を、経過時間から決める.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// 切り替えの種類
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransitionKind {
    /// すぐ切り替える
    Cut,
    /// 前のシーンから次のシーンへ徐々に混ぜる
    #[default]
    Fade,
}

/// 切り替えを始めてからの経過時間 elapsed での、次のシーンの比率(0 = 前のシーンのまま、1 = 次のシーン).
/// 切り替えが終わっていれば None(次のシーンだけを描く). 動きの始めと終わりはゆっくりにする
pub fn mix_ratio(kind: TransitionKind, duration: Duration, elapsed: Duration) -> Option<f32> {
    if kind == TransitionKind::Cut || duration.is_zero() || elapsed >= duration {
        return None;
    }
    let t = (elapsed.as_secs_f32() / duration.as_secs_f32()).clamp(0.0, 1.0);
    Some(t * t * (3.0 - 2.0 * t))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;

    #[test]
    fn 比率と時間の進み() {
        // カット・長さ 0 は混ぜない
        assert_eq!(mix_ratio(TransitionKind::Cut, MS(300), MS(0)), None);
        assert_eq!(mix_ratio(TransitionKind::Fade, MS(0), MS(0)), None);
        // フェード: 始めは前のシーン、半分で半々、終わったら None
        assert_eq!(mix_ratio(TransitionKind::Fade, MS(300), MS(0)), Some(0.0));
        assert!((mix_ratio(TransitionKind::Fade, MS(300), MS(150)).unwrap() - 0.5).abs() < 1e-6);
        assert_eq!(mix_ratio(TransitionKind::Fade, MS(300), MS(300)), None);
        assert_eq!(mix_ratio(TransitionKind::Fade, MS(300), MS(1000)), None);
        // 時間とともに増える
        let v: Vec<f32> = (0..30).map(|i| mix_ratio(TransitionKind::Fade, MS(300), MS(i * 10)).unwrap()).collect();
        assert!(v.windows(2).all(|w| w[1] > w[0]), "{v:?}");
    }
}
