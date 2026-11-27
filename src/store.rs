use dashmap::{DashMap, mapref::entry::Entry};
use std::{convert::Infallible, sync::Arc};

#[derive(Clone)]
pub struct LinkStore {
    links: Arc<DashMap<String, String>>,
}

impl LinkStore {
    pub async fn open() -> Result<Self, Infallible> {
        Ok(Self {
            links: Arc::new(DashMap::new()),
        })
    }

    // true 表示写入成功，false 表示短码冲突，调用方可重新生成。
    pub async fn insert(&self, code: &str, target: &str) -> Result<bool, Infallible> {
        if let Entry::Vacant(entry) = self.links.entry(code.to_owned()) {
            entry.insert(target.to_owned());
            return Ok(true);
        }
        Ok(false)
    }

    pub async fn get(&self, code: &str) -> Result<Option<String>, Infallible> {
        // 在函数内复制 URL，DashMap 的分片锁随临时引用释放。
        Ok(self.links.get(code).map(|entry| entry.value().clone()))
    }
}
