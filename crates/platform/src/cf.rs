//! Utilidades de CoreFoundation.

use objc2_core_foundation::{CFBoolean, CFDictionary, CFMutableDictionary, CFNumber, CFRetained, CFString, CFType, Type};
use objc2_foundation::{NSDictionary, NSString};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use std::ptr::NonNull;

/// Llama a una función `Create`/`Copy` que deja su resultado en un puntero de
/// salida y devuelve un estado. Algunas dejan el objeto aunque fallen: se
/// adopta siempre, así se suelta también entonces.
///
/// # Safety
/// `call` tiene que escribir en el puntero nulo o un `T` válido con +1 (la
/// regla de `Create`), que pasa a ser del resultado.
#[inline]
pub(crate) unsafe fn create<T: Type>(call: impl FnOnce(NonNull<*mut T>) -> i32) -> (i32, Option<CFRetained<T>>) {
    let mut out: *mut T = std::ptr::null_mut();
    let status = call(NonNull::from(&mut out));
    // SAFETY: por el contrato, `out` sigue nulo o es un `T` con +1 que se adopta.
    (status, NonNull::new(out).map(|ptr| unsafe { CFRetained::from_raw(ptr) }))
}

/// Diccionario mutable de claves `CFString`.
pub type Dict = CFRetained<CFMutableDictionary<CFString, CFType>>;

pub fn dict() -> Dict {
    CFMutableDictionary::<CFString, CFType>::empty()
}

pub fn set_i32(d: &Dict, key: &CFString, value: i32) {
    d.set(key, &CFNumber::new_i32(value));
}

pub fn set_bool(d: &Dict, key: &CFString, value: bool) {
    d.set(key, CFBoolean::new(value));
}

/// El diccionario como `CFDictionary` sin tipar (lo que piden las APIs C).
pub fn as_cfdict(d: &Dict) -> &CFDictionary {
    let opaque: &CFMutableDictionary = (**d).as_ref();
    opaque
}

/// `NSDictionary` de pares clave-valor.
pub fn nsdict(pairs: &[(&NSString, &AnyObject)]) -> Retained<NSDictionary<NSString, AnyObject>> {
    let Some(&(k0, v0)) = pairs.first() else {
        return NSDictionary::new();
    };
    if pairs.len() <= 8 {
        let mut keys = [k0; 8];
        let mut values = [v0; 8];
        for (i, &(k, v)) in pairs.iter().enumerate() {
            keys[i] = k;
            values[i] = v;
        }
        return NSDictionary::from_slices(&keys[..pairs.len()], &values[..pairs.len()]);
    }
    let keys: Vec<&NSString> = pairs.iter().map(|(k, _)| *k).collect();
    let values: Vec<&AnyObject> = pairs.iter().map(|(_, v)| *v).collect();
    NSDictionary::from_slices(&keys, &values)
}

/// Un `CFString` como `NSString` (tipos puenteados sin coste).
pub(crate) fn ns(s: &CFString) -> &NSString {
    // SAFETY: CFString y NSString son toll-free bridged: el mismo objeto.
    unsafe { &*(s as *const CFString as *const NSString) }
}

/// Diccionario sin tipar como diccionario de claves `CFString`.
///
/// Sólo se usa con diccionarios cuyas claves son `CFString` por contrato de
/// la API que los devuelve; los valores siguen siendo `CFType` genéricos y
/// se comprueban con `downcast` al leerlos.
pub(crate) fn string_keyed(d: &CFDictionary) -> &CFDictionary<CFString, CFType> {
    // SAFETY: misma representación; el tipo genérico sólo condiciona `get`,
    // que compara claves con CFEqual (válido con cualquier CFType).
    unsafe { &*(d as *const CFDictionary as *const CFDictionary<CFString, CFType>) }
}
