//! Keys a later layer leaves behind when it changes a tagged enum's variant,
//! dropped before the layers are extracted.

use figment::Provider;

/// Config keys holding an internally tagged enum, with their tag field.
///
/// Figment merges dictionaries key by key, so a layer that switches such a
/// key to another variant would inherit the lower layers' fields for the old
/// variant, which `deny_unknown_fields` refuses (issue #101). Lists such as
/// `storage.fallbacks` are replaced whole by figment and need no entry.
const TAGGED_ENUM_KEYS: &[(&str, &str)] = &[
    ("storage.primary", "kind"),
    ("storage.encryption.key_vault", "source"),
    ("auth.client_key", "source"),
    ("auth.client_secret", "source"),
];

/// For each layer, lowest precedence first, the tagged-enum keys it must
/// drop: those a higher layer switches to a different variant. A layer that
/// names no tag, or the same tag, still merges key by key, so
/// `FALCON_STORAGE__PRIMARY__ROOT` alone overrides the default root.
pub(super) fn stale_tagged_keys<const N: usize>(
    layers: &[Option<FigmentData>; N],
) -> [Vec<&'static str>; N] {
    let mut stale: [Vec<&'static str>; N] = std::array::from_fn(|_| Vec::new());
    for &(key, tag) in TAGGED_ENUM_KEYS {
        let mut current: Option<&str> = None;
        for (index, layer) in layers.iter().enumerate() {
            let Some(found) = layer.as_ref().and_then(|data| tag_in(data, key, tag)) else {
                continue;
            };
            if current.is_some_and(|current| current != found) {
                for lower in &mut stale[..index] {
                    if !lower.contains(&key) {
                        lower.push(key);
                    }
                }
            }
            current = Some(found);
        }
    }
    stale
}

/// One provider's data: a dictionary per profile.
pub(super) type FigmentData = figment::value::Map<figment::Profile, figment::value::Dict>;

/// The string tag a layer sets at `key.tag`, in any profile.
fn tag_in<'a>(data: &'a FigmentData, key: &str, tag: &str) -> Option<&'a str> {
    data.values().find_map(|dict| {
        let mut segments = key.split('.');
        let mut value = dict.get(segments.next()?)?;
        for segment in segments {
            value = value.as_dict()?.get(segment)?;
        }
        value.as_dict()?.get(tag)?.as_str()
    })
}

/// A provider with some dotted keys removed from its data, so a higher
/// layer's variant replaces them wholesale instead of merging into them.
/// Metadata passes through, so errors still name the original source.
pub(super) struct Pruned<P> {
    inner: P,
    keys: Vec<&'static str>,
}

impl<P> Pruned<P> {
    pub(super) fn new(inner: P, keys: Vec<&'static str>) -> Self {
        Self { inner, keys }
    }
}

impl<P: Provider> Provider for Pruned<P> {
    fn metadata(&self) -> figment::Metadata {
        self.inner.metadata()
    }

    fn data(&self) -> Result<FigmentData, figment::Error> {
        let mut data = self.inner.data()?;
        for dict in data.values_mut() {
            for key in &self.keys {
                remove_dotted(dict, key);
            }
        }
        Ok(data)
    }

    fn profile(&self) -> Option<figment::Profile> {
        self.inner.profile()
    }
}

/// Remove the dotted `key` from `dict`, if every parent along it is a
/// dictionary.
fn remove_dotted(dict: &mut figment::value::Dict, key: &str) {
    match key.split_once('.') {
        None => {
            dict.remove(key);
        }
        Some((head, rest)) => {
            if let Some(figment::value::Value::Dict(_, child)) = dict.get_mut(head) {
                remove_dotted(child, rest);
            }
        }
    }
}
