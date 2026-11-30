//! Condemned 2 port: host access to AVM1, the way the game drives Scaleform GFx
//! (GFxMovie::Invoke / SetVariable / GetVariable).  `avm1` is a private module,
//! so these live inside the crate.

use crate::avm1::{Activation, ActivationIdentifier, ExecutionReason, Value as Avm1Value};
use crate::context::UpdateContext;
use crate::display_object::TDisplayObject;
use crate::external::Value as ExternalValue;
use crate::string::AvmString;
use crate::Player;

/// Splits `a.b.name` into the object at `a.b` (got through the scope chain from the root, so
/// `_global`, `_root`, `_level0` work) and `name`.  Ruffle's own target-path parser takes the
/// left side as a clip path, which misses `_global.x`.
fn parent_of<'gc>(
    act: &mut Activation<'_, 'gc>,
    path: &str,
) -> Option<(crate::avm1::Object<'gc>, AvmString<'gc>)> {
    let dot = path.rfind('.')?;
    let parent = AvmString::new_utf8(act.gc(), &path[..dot]);
    let name = AvmString::new_utf8(act.gc(), &path[dot + 1..]);
    let v: Avm1Value = act.get_variable(parent).ok()?.into();
    match v {
        Avm1Value::Object(o) => Some((o, name)),
        Avm1Value::MovieClip(_) => Some((v.coerce_to_object(act).ok()??, name)),
        _ => None,
    }
}

/// `avm1_get` on a live context (e.g. inside an ExternalInterface provider call).
pub fn avm1_get_in(context: &mut UpdateContext<'_>, path: &str) -> Option<ExternalValue> {
    let root = context.stage.root_clip()?;
    let mut act = Activation::from_nothing(context, ActivationIdentifier::root("[c2 get]"), root);
    let v: Avm1Value = if path.contains('.') {
        let (obj, name) = parent_of(&mut act, path)?;
        obj.get(name, &mut act).ok()?
    } else {
        let p = AvmString::new_utf8(act.gc(), path);
        act.get_variable(p).ok()?.into()
    };
    ExternalValue::from_avm1(&mut act, v).ok()
}

/// `avm1_set` on a live context.  False when the parent object does not exist.
pub fn avm1_set_in(context: &mut UpdateContext<'_>, path: &str, value: ExternalValue) -> bool {
    let Some(root) = context.stage.root_clip() else {
        return false;
    };
    let mut act = Activation::from_nothing(context, ActivationIdentifier::root("[c2 set]"), root);
    let v = value.into_avm1(&mut act);
    if path.contains('.') {
        let Some((obj, name)) = parent_of(&mut act, path) else {
            return false;
        };
        obj.set(name, v, &mut act).is_ok()
    } else {
        let p = AvmString::new_utf8(act.gc(), path);
        act.set_variable(p, v).is_ok()
    }
}

impl Player {
    /// Reads an AVM1 path (`_global.g_nX`, `_root.mc.var`), resolved from the root clip.
    pub fn avm1_get(&mut self, path: &str) -> Option<ExternalValue> {
        self.mutate_with_update_context(|context| avm1_get_in(context, path))
    }

    /// Writes an AVM1 path, resolved from the root clip.  False when there is no root yet.
    pub fn avm1_set(&mut self, path: &str, value: ExternalValue) -> bool {
        self.mutate_with_update_context(|context| avm1_set_in(context, path, value))
    }

    /// Calls an AVM1 function by path (`a.b.Fn` calls Fn on a.b; a bare name resolves on the
    /// scope chain with `this` = root).  None when the path or the call fails.
    pub fn avm1_call(&mut self, path: &str, args: Vec<ExternalValue>) -> Option<ExternalValue> {
        self.mutate_with_update_context(|context| {
            let root = context.stage.root_clip()?;
            let mut act =
                Activation::from_nothing(context, ActivationIdentifier::root("[c2 invoke]"), root);
            let args: Vec<Avm1Value> = args.into_iter().map(|v| v.into_avm1(&mut act)).collect();
            let result = if path.contains('.') {
                let (obj, name) = parent_of(&mut act, path)?;
                obj.call_method(name, &args, &mut act, ExecutionReason::Special).ok()?
            } else {
                let name = AvmString::new_utf8(act.gc(), path);
                let Avm1Value::Object(f) = act.get_variable(name).ok()?.into() else {
                    return None;
                };
                let this = root.object1_or_undef();
                f.call(name, &mut act, this, &args).ok()?
            };
            ExternalValue::from_avm1(&mut act, result).ok()
        })
    }
}

impl Player {
    /// GFx compatibility: Scaleform fires a `_root.onLoad` that frame-1 code defines (Flash does
    /// not; the C2 movies rely on it, e.g. system.fla's onLoad builds Monolith.SystemLayer).
    /// None while the root has not run its first frame, else whether onLoad was there.
    pub fn gfx_root_onload(&mut self) -> Option<bool> {
        let ran = self.mutate_with_update_context(|context| {
            let root = context.stage.root_clip()?;
            Some(root.as_movie_clip().is_some_and(|mc| mc.current_frame() >= 1))
        })?;
        if !ran {
            return None;
        }
        match self.avm1_get("_root.onLoad") {
            Some(ExternalValue::Undefined) | Some(ExternalValue::Null) | None => Some(false),
            Some(_) => Some(self.avm1_call("_root.onLoad", Vec::new()).is_some()),
        }
    }
}

// ---------------------------------------------------------------- GFx translator

/// The host's string translator (GFxTranslator; CLTUI's is 821c3c58: only text starting with '#' and
/// longer than one character is sent, the game installs LoadString).  Scaleform runs it on every text
/// field's text, both the SWF's initial text and text set from ActionScript (`tf.text =
/// "#IDS_TAKE_AMMO"`, player_all.swf); `None` (or an empty answer) keeps the text as it is.
pub type Translator = Box<dyn Fn(&str) -> Option<String>>;

thread_local! {
    static TRANSLATOR: std::cell::RefCell<Option<Translator>> = const { std::cell::RefCell::new(None) };
}

/// Installs (or clears) the translator for every movie on this thread (GFx keeps it on the loader).
pub fn set_translator(t: Option<Translator>) {
    TRANSLATOR.with(|c| *c.borrow_mut() = t);
}

/// The translation of `text` when it is a '#' key the translator knows, and the key's length in `text`.
/// Trailing newlines are not part of the key (an HTML field's `</p>` leaves one) and stay in the field.
pub(crate) fn translate(text: &crate::string::WStr) -> Option<(crate::string::WString, usize)> {
    let mut n = text.len();
    while n > 0 && matches!(text.at(n - 1), 10 | 13) {
        n -= 1;
    }
    let key = &text[..n];
    if key.len() < 2 || key.at(0) != u16::from(b'#') {
        return None;
    }
    let key = key.to_utf8_lossy();
    TRANSLATOR.with(|c| {
        let t = c.borrow();
        let s = (t.as_ref()?)(&key)?;
        (!s.is_empty()).then(|| (crate::string::WString::from_utf8(&s), n))
    })
}

/// GFx translates a text field's plain text (HTML already parsed): the key's characters take the
/// translation, keeping the format of the span they start in.
pub(crate) fn translate_spans(spans: &mut crate::html::FormatSpans) {
    if let Some((t, n)) = translate(spans.text()) {
        spans.replace_text(0, n, &t);
    }
}
