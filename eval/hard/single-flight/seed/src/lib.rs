use std::collections::HashMap;
use std::sync::Mutex;

/// A cache shared between threads. Values are loaded on first use.
#[derive(Default)]
pub struct Cache {
    values: Mutex<HashMap<String, String>>,
}

impl Cache {
    pub fn new() -> Self {
        Self::default()
    }

    /// The loaded value of `key`, without loading it.
    pub fn get(&self, key: &str) -> Option<String> {
        self.values.lock().unwrap().get(key).cloned()
    }

    /// The value of `key`, from `load` when it is missing.
    pub fn get_or_load<E>(
        &self,
        key: &str,
        load: impl FnOnce() -> Result<String, E>,
    ) -> Result<String, E> {
        if let Some(value) = self.get(key) {
            return Ok(value);
        }
        let value = load()?;
        self.values
            .lock()
            .unwrap()
            .insert(key.to_string(), value.clone());
        Ok(value)
    }
}
