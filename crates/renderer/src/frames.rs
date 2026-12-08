use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::RwLock;

/// デコード済みの映像フレーム(RGBA, 1 画素 4 バイト)
#[derive(Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<Vec<u8>>,
    /// 更新のたびに増える番号(テクスチャの再転送の判定に使う)
    pub seq: u64,
}

/// 入力元ごとの最新のフレーム. 複製して共有する
#[derive(Clone, Default)]
pub struct FrameStore {
    inner: Arc<RwLock<HashMap<String, Frame>>>,
}

impl FrameStore {
    pub fn put(&self, source: &str, width: u32, height: u32, rgba: Vec<u8>) {
        self.put_shared(source, width, height, Arc::new(rgba));
    }

    /// ほかにも渡す(録画・配信など)画を、複製せずに置く
    pub fn put_shared(&self, source: &str, width: u32, height: u32, rgba: Arc<Vec<u8>>) {
        let mut g = self.inner.write();
        let seq = g.get(source).map(|f| f.seq + 1).unwrap_or(1);
        g.insert(source.to_string(), Frame { width, height, rgba, seq });
    }

    pub fn get(&self, source: &str) -> Option<Frame> {
        self.inner.read().get(source).cloned()
    }

    pub fn remove(&self, source: &str) {
        self.inner.write().remove(source);
    }

    /// キーが prefix で始まる入力元をすべて消す(参加者が抜けたときなど)
    pub fn remove_prefix(&self, prefix: &str) {
        self.inner.write().retain(|k, _| !k.starts_with(prefix));
    }

    pub fn sources(&self) -> Vec<String> {
        self.inner.read().keys().cloned().collect()
    }
}
