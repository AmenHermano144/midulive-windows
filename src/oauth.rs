//! Tokens OAuth de una cuenta (Twitch o YouTube), compartidos entre los hilos
//! de la API y del chat, con renovación de uno en uno.

use anyhow::Result;
use parking_lot::Mutex;

struct Session {
    access: String,
    refresh: String,
    /// Aumenta en cada renovación: evita renovar dos veces con el mismo refresh
    /// token (en clientes públicos sólo vale una vez).
    generation: u64,
}

type RefreshCallback = Box<dyn Fn(String, String) + Send + Sync>;

pub struct TokenStore {
    session: Mutex<Session>,
    /// Un solo refresco a la vez (sólo lo toman los hilos de fondo). La petición
    /// va sin el cerrojo de `session`: la interfaz lo toma para leer los tokens
    /// y con la red mal se quedaría congelada lo que tardase.
    refreshing: Mutex<()>,
    /// Avisa nada más rotar los tokens: en Twitch el refresh token anterior deja de valer.
    on_refresh: Mutex<Option<RefreshCallback>>,
}

impl TokenStore {
    pub fn new(access: String, refresh: String) -> Self {
        Self {
            session: Mutex::new(Session { access, refresh, generation: 0 }),
            refreshing: Mutex::new(()),
            on_refresh: Mutex::new(None),
        }
    }

    pub fn set_on_refresh(&self, callback: impl Fn(String, String) + Send + Sync + 'static) {
        *self.on_refresh.lock() = Some(Box::new(callback));
    }

    /// (access, refresh) actuales, para guardarlos en la configuración.
    pub fn tokens(&self) -> (String, String) {
        let s = self.session.lock();
        (s.access.clone(), s.refresh.clone())
    }

    /// Token actual y su generación.
    pub fn access_token(&self) -> (String, u64) {
        let s = self.session.lock();
        (s.access.clone(), s.generation)
    }

    /// Renueva los tokens con `renew` si nadie lo ha hecho desde `generation`.
    /// `renew` recibe el refresh token y devuelve el access token nuevo y el
    /// refresh token nuevo, o `None` para conservar el anterior.
    pub fn refresh(&self, generation: u64, renew: impl FnOnce(&str) -> Result<(String, Option<String>)>) -> Result<()> {
        let _one = self.refreshing.lock();
        let refresh = {
            let s = self.session.lock();
            if s.generation != generation {
                return Ok(());
            }
            s.refresh.clone()
        };
        let (access, refresh) = renew(&refresh)?;
        let (access, refresh) = {
            let mut s = self.session.lock();
            s.access = access;
            if let Some(refresh) = refresh {
                s.refresh = refresh;
            }
            s.generation += 1;
            (s.access.clone(), s.refresh.clone())
        };
        if let Some(cb) = self.on_refresh.lock().as_ref() {
            cb(access, refresh);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn renews_once_per_generation() {
        let store = TokenStore::new("a0".into(), "r0".into());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        store.set_on_refresh(move |access, refresh| log.lock().push((access, refresh)));
        let (_, generation) = store.access_token();
        store.refresh(generation, |refresh| Ok((format!("a1-{refresh}"), Some("r1".into())))).unwrap();
        // Otro hilo con la misma generación ya llega tarde: no se renueva otra vez.
        store.refresh(generation, |_| panic!("ya renovado")).unwrap();
        // Sin refresh token nuevo se conserva el anterior.
        store.refresh(generation + 1, |_| Ok(("a2".into(), None))).unwrap();
        assert_eq!(store.tokens(), ("a2".to_string(), "r1".to_string()));
        assert_eq!(store.access_token().1, generation + 2);
        assert_eq!(*seen.lock(), [("a1-r0".to_string(), "r1".to_string()), ("a2".to_string(), "r1".to_string())]);
        // Si falla, los tokens no cambian ni se avisa.
        assert!(store.refresh(generation + 2, |_| anyhow::bail!("sin red")).is_err());
        assert_eq!(store.access_token(), ("a2".to_string(), generation + 2));
        assert_eq!(seen.lock().len(), 2);
    }
}
