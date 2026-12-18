//! Deshacer y rehacer de escenas, fuentes y lienzo mediante instantáneas.
//!
//! Cada paso conserva el estado completo anterior al cambio. Las escenas
//! idénticas se comparten entre pasos y sólo se copian al editarlas o restaurarlas.
//! Las ediciones continuas sobre una misma fuente (teclear en sus
//! propiedades, moverla con las flechas) se funden en un único paso.
//!
//! El estado de reproducción de las cuentas atrás (en marcha, en pausa) es un
//! control en directo, no una edición: ni crea pasos ni se rebobina al deshacer.

use crate::config::{CountdownState, Scene, Source, SourceKind};
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::{Duration, Instant};

fn source_eq(a: &Source, b: &Source) -> bool {
    match (&a.kind, &b.kind) {
        (SourceKind::Countdown(x), SourceKind::Countdown(y)) if x.state != y.state => {
            let mut a = a.clone();
            if let SourceKind::Countdown(x) = &mut a.kind {
                x.state = y.state;
            }
            a == *b
        }
        _ => a == b,
    }
}

fn scene_eq(a: &Scene, b: &Scene) -> bool {
    a.id == b.id
        && a.name == b.name
        && a.sources.len() == b.sources.len()
        && a.sources.iter().zip(&b.sources).all(|(x, y)| source_eq(x, y))
}

fn scenes_eq(a: &[Rc<Scene>], b: &[Scene]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| scene_eq(x, y))
}

/// Conserva en `next` el estado de reproducción actual de las cuentas atrás.
pub fn keep_countdown_state(next: &mut [Scene], current: &[Scene]) {
    let state_of = |id: u64| -> Option<CountdownState> {
        current.iter().flat_map(|s| &s.sources).find(|s| s.id == id).and_then(|s| match &s.kind {
            SourceKind::Countdown(c) => Some(c.state),
            _ => None,
        })
    };
    for source in next.iter_mut().flat_map(|s| &mut s.sources) {
        let id = source.id;
        if let SourceKind::Countdown(c) = &mut source.kind
            && let Some(state) = state_of(id)
        {
            c.state = state;
        }
    }
}

const MAX_STEPS: usize = 200;
/// Ediciones seguidas de la misma fuente a menos de esto forman un solo paso.
const MERGE_WINDOW: Duration = Duration::from_millis(1200);
/// Un ajuste inmediato tras crear o pegar una fuente (p. ej. «ajustar al
/// lienzo») pertenece a la misma operación; una edición humana posterior, no.
const FOLLOW_UP_WINDOW: Duration = Duration::from_millis(250);

#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub scenes: Vec<Scene>,
    pub active_scene: u64,
}

struct Snapshot {
    scenes: Vec<Rc<Scene>>,
    active_scene: u64,
}

impl Snapshot {
    fn capture(scenes: &[Scene], active_scene: u64, previous: &[Rc<Scene>]) -> Self {
        let scenes = scenes.iter().enumerate().map(|(i, scene)| {
            match previous.get(i) {
                Some(old) if old.as_ref() == scene => old.clone(),
                _ => Rc::new(scene.clone()),
            }
        }).collect();
        Self { scenes, active_scene }
    }

    fn restore(&self) -> Step {
        Step { scenes: self.scenes.iter().map(|s| s.as_ref().clone()).collect(), active_scene: self.active_scene }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    AddedSource { scene: u64, source: u64 },
    ModifiedSource { scene: u64, source: u64 },
    Other,
}

pub struct History {
    undo: VecDeque<Snapshot>,
    redo: Vec<Snapshot>,
    /// Estado tras el último cambio registrado.
    base: Snapshot,
    last: Option<(Change, Instant)>,
}

impl History {
    pub fn new(scenes: &[Scene], active_scene: u64) -> Self {
        Self {
            undo: VecDeque::new(),
            redo: Vec::new(),
            base: Snapshot::capture(scenes, active_scene, &[]),
            last: None,
        }
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Registra el estado actual. Si no cambió nada sólo recuerda la escena
    /// activa. Con `merge`, una edición de la misma fuente que la anterior se
    /// funde con ella.
    pub fn record(&mut self, scenes: &[Scene], active_scene: u64, merge: bool) {
        self.record_at(scenes, active_scene, merge, Instant::now());
    }

    fn record_at(&mut self, scenes: &[Scene], active_scene: u64, merge: bool, now: Instant) {
        if scenes_eq(&self.base.scenes, scenes) {
            self.base.active_scene = active_scene;
            return;
        }
        let change = if merge { classify(&self.base.scenes, scenes) } else { Change::Other };
        let merged = merge && self.merges_with_last(change, now);
        let next = Snapshot::capture(scenes, active_scene, &self.base.scenes);
        let previous = std::mem::replace(&mut self.base, next);
        if !merged {
            self.undo.push_back(previous);
            if self.undo.len() > MAX_STEPS {
                self.undo.pop_front();
            }
        } else if self.undo.back().is_some_and(|top| scenes_eq(&top.scenes, scenes)) {
            // Las ediciones fundidas se anularon entre sí (mostrar y ocultar, p. ej.).
            self.undo.pop_back();
        }
        self.redo.clear();
        // Fundido con una creación, el paso sigue siendo «añadir»: sólo lo
        // inmediato se le une, no las ediciones que vengan luego.
        let kind = match self.last {
            Some((added @ Change::AddedSource { .. }, _)) if merged => added,
            _ => change,
        };
        self.last = (merge && kind != Change::Other).then_some((kind, now));
    }

    fn merges_with_last(&self, change: Change, now: Instant) -> bool {
        let Change::ModifiedSource { scene, source } = change else { return false };
        match self.last {
            Some((Change::ModifiedSource { scene: s, source: x }, at)) => {
                (s, x) == (scene, source) && now.saturating_duration_since(at) <= MERGE_WINDOW
            }
            Some((Change::AddedSource { scene: s, source: x }, at)) => {
                (s, x) == (scene, source) && now.saturating_duration_since(at) <= FOLLOW_UP_WINDOW
            }
            _ => false,
        }
    }

    /// Aplica `fix` al estado registrado y a todos los pasos sin crear ninguno:
    /// para lo que no es una edición del usuario, como el id que Windows da a una
    /// pantalla. `fix` devuelve si ha cambiado la fuente.
    pub fn patch(&mut self, fix: impl Fn(&mut Source) -> bool) {
        let snapshots = std::iter::once(&mut self.base).chain(self.undo.iter_mut()).chain(self.redo.iter_mut());
        for scene in snapshots.flat_map(|s| s.scenes.iter_mut()) {
            let mut copy = scene.as_ref().clone();
            if copy.sources.iter_mut().fold(false, |changed, source| fix(source) | changed) {
                *scene = Rc::new(copy);
            }
        }
    }

    /// Devuelve el estado al que volver. Registra antes cualquier cambio pendiente.
    pub fn undo(&mut self) -> Option<Step> {
        let step = self.undo.pop_back()?;
        self.redo.push(std::mem::replace(&mut self.base, step));
        self.last = None;
        Some(self.base.restore())
    }

    pub fn redo(&mut self) -> Option<Step> {
        let step = self.redo.pop()?;
        self.undo.push_back(std::mem::replace(&mut self.base, step));
        self.last = None;
        Some(self.base.restore())
    }
}

/// Qué tocó el paso de `old` a `new`, para decidir si se funde con el anterior.
fn classify(old: &[Rc<Scene>], new: &[Scene]) -> Change {
    if old.len() != new.len() || old.iter().zip(new).any(|(a, b)| a.id != b.id) {
        return Change::Other;
    }
    let mut changed = old.iter().zip(new).filter(|(a, b)| !scene_eq(a, b));
    let (Some((a, b)), None) = (changed.next(), changed.next()) else { return Change::Other };
    if a.name != b.name {
        return Change::Other;
    }
    let scene = b.id;
    let n = a.sources.len();
    if b.sources.len() == n + 1 && a.sources.iter().zip(&b.sources).all(|(x, y)| source_eq(x, y)) {
        return Change::AddedSource { scene, source: b.sources[n].id };
    }
    if a.sources.len() != b.sources.len() || a.sources.iter().zip(&b.sources).any(|(x, y)| x.id != y.id) {
        return Change::Other;
    }
    let mut touched = a.sources.iter().zip(&b.sources).filter(|(x, y)| !source_eq(x, y));
    match (touched.next(), touched.next()) {
        (Some((_, y)), None) => Change::ModifiedSource { scene, source: y.id },
        _ => Change::Other,
    }
}

/// Tras deshacer o rehacer (de `prev` a `next`): qué escena mostrar y qué
/// fuente seleccionar, para que se vea lo que ha cambiado.
pub fn focus_after(
    prev: &[Scene],
    next: &[Scene],
    current: (u64, Option<u64>),
    step_active: u64,
) -> (u64, Option<u64>) {
    let exists = |id: u64| next.iter().any(|s| s.id == id);
    let changed = next
        .iter()
        .find(|s| !prev.iter().find(|p| p.id == s.id).is_some_and(|p| scene_eq(p, s)))
        .map(|s| s.id);
    let Some(first_id) = next.first().map(|s| s.id) else { return (current.0, None) };
    let active = changed
        .or(exists(current.0).then_some(current.0))
        .or(exists(step_active).then_some(step_active))
        .unwrap_or(first_id);
    let Some(scene) = next.iter().find(|s| s.id == active) else { return (active, None) };
    let Some(before) = prev.iter().find(|s| s.id == active) else { return (active, None) };
    let touched = scene
        .sources
        .iter()
        .rev()
        .find(|src| !before.sources.iter().find(|p| p.id == src.id).is_some_and(|p| source_eq(p, src)))
        .map(|s| s.id);
    let kept = current.1.filter(|id| scene.sources.iter().any(|s| s.id == *id));
    (active, touched.or(kept))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Source, SourceKind};

    fn scene(id: u64, sources: &[(u64, f32)]) -> Scene {
        let mut scene = Scene::new("Escena");
        scene.id = id;
        scene.sources = sources
            .iter()
            .map(|&(id, x)| {
                let mut s = Source::new("Color", SourceKind::Color { rgb: 0 }, (1920, 1080));
                s.id = id;
                s.x = x;
                s
            })
            .collect();
        scene
    }

    #[core::prelude::v1::test]
    fn undo_and_redo_walk_the_steps() {
        let s0 = vec![scene(1, &[])];
        let s1 = vec![scene(1, &[(10, 0.)])];
        let s2 = vec![scene(1, &[(10, 50.)])];
        let mut h = History::new(&s0, 1);
        h.record(&s0, 1, true);
        assert!(!h.can_undo(), "sin cambios no hay paso");
        h.record(&s1, 1, false);
        h.record(&s2, 1, false);
        assert_eq!(h.undo().unwrap().scenes, s1);
        assert_eq!(h.undo().unwrap().scenes, s0);
        assert!(h.undo().is_none());
        assert_eq!(h.redo().unwrap().scenes, s1);
        // Un cambio nuevo descarta lo que se podía rehacer.
        h.record(&[scene(1, &[(10, 7.)])], 1, false);
        assert!(!h.can_redo());
    }

    #[core::prelude::v1::test]
    fn patches_reach_every_step_without_adding_one() {
        let s0 = vec![scene(1, &[(10, 0.)])];
        let s1 = vec![scene(1, &[(10, 50.)])];
        let s2 = vec![scene(1, &[(10, 80.)])];
        let mut h = History::new(&s0, 1);
        h.record(&s1, 1, false);
        h.record(&s2, 1, false);
        h.undo();
        // Algo ajeno a las ediciones cambia la fuente 10 en todas partes.
        let fix = |s: &mut Source| {
            let changed = s.name != "Arreglada";
            s.name = "Arreglada".into();
            changed
        };
        h.patch(fix);
        let fixed = |mut scenes: Vec<Scene>| {
            scenes.iter_mut().flat_map(|s| &mut s.sources).for_each(|s| s.name = "Arreglada".into());
            scenes
        };
        assert_eq!(h.redo().unwrap().scenes, fixed(s2.clone()));
        assert_eq!(h.undo().unwrap().scenes, fixed(s1.clone()));
        assert_eq!(h.undo().unwrap().scenes, fixed(s0.clone()));
        assert!(h.undo().is_none(), "no añade pasos");
    }

    #[core::prelude::v1::test]
    fn untouched_scenes_are_shared_across_the_undo_limit() {
        let mut scenes = [scene(1, &[(10, 0.)]), scene(2, &[(20, 0.)])];
        let mut h = History::new(&scenes, 1);
        let untouched = h.base.scenes[1].clone();
        for x in 1..=MAX_STEPS + 2 {
            scenes[0].sources[0].x = x as f32;
            h.record(&scenes, 1, false);
        }
        assert_eq!(h.undo.len(), MAX_STEPS);
        assert!(h.undo.iter().all(|s| Rc::ptr_eq(&s.scenes[1], &untouched)));
        assert_eq!(h.undo.front().unwrap().scenes[0].sources[0].x, 2.);
    }

    #[core::prelude::v1::test]
    fn continuous_edits_of_one_source_merge() {
        let t = Instant::now();
        let mut h = History::new(&[scene(1, &[(10, 0.), (11, 0.)])], 1);
        h.record_at(&[scene(1, &[(10, 1.), (11, 0.)])], 1, true, t);
        h.record_at(&[scene(1, &[(10, 2.), (11, 0.)])], 1, true, t + Duration::from_millis(300));
        h.record_at(&[scene(1, &[(10, 3.), (11, 0.)])], 1, true, t + Duration::from_millis(600));
        assert_eq!(h.undo.len(), 1, "tres empujones seguidos son un paso");
        // Otra fuente, o pasado el intervalo, es un paso nuevo.
        h.record_at(&[scene(1, &[(10, 3.), (11, 5.)])], 1, true, t + Duration::from_millis(700));
        h.record_at(&[scene(1, &[(10, 3.), (11, 6.)])], 1, true, t + Duration::from_secs(5));
        assert_eq!(h.undo.len(), 3);
        // Un arrastre (sin fusión) nunca se funde.
        h.record_at(&[scene(1, &[(10, 3.), (11, 9.)])], 1, false, t + Duration::from_millis(5100));
        assert_eq!(h.undo.len(), 4);
    }

    #[core::prelude::v1::test]
    fn merged_edits_that_cancel_out_leave_no_step() {
        let t = Instant::now();
        let s0 = [scene(1, &[(10, 0.)])];
        let mut h = History::new(&s0, 1);
        h.record_at(&[scene(1, &[(10, 4.)])], 1, true, t);
        h.record_at(&s0, 1, true, t + Duration::from_millis(100));
        assert!(!h.can_undo());
    }

    #[core::prelude::v1::test]
    fn adding_then_fitting_is_one_step() {
        let t = Instant::now();
        let mut h = History::new(&[scene(1, &[])], 1);
        h.record_at(&[scene(1, &[(10, 0.)])], 1, true, t);
        h.record_at(&[scene(1, &[(10, 9.)])], 1, true, t + Duration::from_millis(1));
        assert_eq!(h.undo.len(), 1);
        // Pero una edición posterior a la creación es otro paso.
        h.record_at(&[scene(1, &[(10, 12.)])], 1, true, t + Duration::from_secs(1));
        assert_eq!(h.undo.len(), 2);
    }

    #[core::prelude::v1::test]
    fn countdown_playback_is_not_an_edit() {
        let with_state = |state: CountdownState, size: f32| {
            let mut s = scene(1, &[]);
            let style = crate::config::CountdownStyle { size, ..Default::default() };
            let countdown = crate::config::Countdown { state, style, ..Default::default() };
            let mut source = Source::new("Cuenta", SourceKind::Countdown(countdown), (1920, 1080));
            source.id = 10;
            s.sources.push(source);
            vec![s]
        };
        let running = CountdownState::Running { ends_at_ms: 1 };
        let mut h = History::new(&with_state(CountdownState::Stopped, 120.), 1);
        h.record(&with_state(running, 120.), 1, true);
        assert!(!h.can_undo(), "iniciarla no es un paso");
        h.record(&with_state(running, 200.), 1, false);
        // Deshacer el cambio de estilo no la para.
        let mut scenes = h.undo().unwrap().scenes;
        keep_countdown_state(&mut scenes, &with_state(running, 200.));
        assert_eq!(scenes, with_state(running, 120.));
    }

    #[core::prelude::v1::test]
    fn focus_shows_what_changed() {
        let a = scene(1, &[(10, 0.), (11, 0.)]);
        let b = scene(2, &[(20, 0.)]);
        // Deshacer un movimiento en la escena 2 estando en la 1: cambia a la 2 y selecciona la fuente.
        let prev = vec![a.clone(), scene(2, &[(20, 80.)])];
        let next = vec![a.clone(), b.clone()];
        assert_eq!(focus_after(&prev, &next, (1, Some(10)), 1), (2, Some(20)));
        // Deshacer un borrado recupera y selecciona la fuente.
        let prev = vec![scene(1, &[(10, 0.)]), b.clone()];
        let next = vec![a.clone(), b.clone()];
        assert_eq!(focus_after(&prev, &next, (1, None), 1), (1, Some(11)));
        // Deshacer «nueva escena» vuelve a la que estaba activa.
        let prev = vec![a.clone(), b.clone(), scene(3, &[])];
        let next = vec![a.clone(), b.clone()];
        assert_eq!(focus_after(&prev, &next, (3, None), 2), (2, None));
    }
}
