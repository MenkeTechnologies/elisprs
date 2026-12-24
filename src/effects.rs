//! What macro-expanding a top-level form changed, for the bytecode cache.
//!
//! `load` macro-expands each form and then evaluates the expansion, and both
//! halves can change the interpreter: `cl-defstruct` registers its class while
//! it is being expanded, `defclass` and `cl-defgeneric` consult that class to
//! expand the next form, `eval-and-compile` defines functions, and a user's own
//! macro may `push` onto a list. A cache hit runs the compiled expansion only,
//! so whatever the first half did has to be known when the entry is written.
//!
//! [`Arena`] is the heap with a write journal. While a form is being expanded
//! and lowered the journal holds the original contents of every object that
//! already existed and was written to; [`ElispHost::end_expansion`] compares
//! them with the heap afterwards and reports an [`Expansion`]. Objects created
//! by the expansion itself are not changes: nothing outside it can see them
//! except through a changed object.
//!
//! [`ElispHost::end_expansion`]: crate::host::ElispHost::end_expansion

use crate::host::{MatchData, Obj};
use fusevm::Value;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::{Deref, Index, IndexMut};
use std::rc::Rc;
use std::slice::SliceIndex;

/// The effects of expanding one form that a cache hit can apply directly.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Replay {
    /// Symbols that became special: the compiler marks a `defvar`'s variable,
    /// and a hit does not compile.
    pub special: Vec<u32>,
    /// Variables left holding a number, a boolean or nil. `gensym-counter` is
    /// the common one.
    pub values: Vec<(u32, Value)>,
    /// The match data a search in an expander left behind.
    pub match_data: Option<MatchData>,
}

/// What expanding a form did to the state that existed before it.
pub enum Expansion {
    /// Everything it changed is in the [`Replay`].
    Replayable(Replay),
    /// It changed something else, so a hit has to expand the form again.
    Effectful,
}

/// A symbol's cells, as the journal saves them.
struct SymbolCells {
    value: Option<Value>,
    function: Option<Value>,
    buffer_local_auto: bool,
    alias_of: Option<u32>,
    special: bool,
}

/// Contents saved before the first write to an object.
enum Saved {
    Symbol(SymbolCells),
    Cons(Value, Value),
}

pub(crate) struct Journal {
    /// Arena length when the expansion began; objects below it are journalled.
    start: usize,
    saved: HashMap<u32, Saved>,
    /// Lexical cells captured by closures that existed at `start`, by address,
    /// with the value each held when such a closure was first called.
    cells: HashMap<usize, (Rc<RefCell<Value>>, Value)>,
    /// A change that is not compared with anything: a write to a vector, hash
    /// table or string, or output.
    other: bool,
}

/// The heap. Reads go straight to the vector; every way of writing to an object
/// passes through [`Arena::get_mut`] or `IndexMut`, which keep the journal.
#[derive(Default)]
pub struct Arena {
    objs: Vec<Obj>,
    journal: Option<Journal>,
}

impl Clone for Arena {
    /// A copy of the heap. The journal belongs to the expansion in progress in
    /// the original.
    fn clone(&self) -> Self {
        Arena {
            objs: self.objs.clone(),
            journal: None,
        }
    }
}

impl Deref for Arena {
    type Target = Vec<Obj>;
    fn deref(&self) -> &Vec<Obj> {
        &self.objs
    }
}

impl<I: SliceIndex<[Obj]>> Index<I> for Arena {
    type Output = I::Output;
    fn index(&self, i: I) -> &I::Output {
        &self.objs[i]
    }
}

impl IndexMut<usize> for Arena {
    fn index_mut(&mut self, i: usize) -> &mut Obj {
        self.save(i);
        &mut self.objs[i]
    }
}

impl Arena {
    pub fn push(&mut self, obj: Obj) {
        self.objs.push(obj);
    }

    pub fn get_mut(&mut self, i: usize) -> Option<&mut Obj> {
        self.save(i);
        self.objs.get_mut(i)
    }

    /// `get_mut` for a write that changes no Lisp-visible state, such as filling
    /// in a hash table's index.
    pub fn get_mut_unjournalled(&mut self, i: usize) -> Option<&mut Obj> {
        self.objs.get_mut(i)
    }

    fn save(&mut self, i: usize) {
        let Some(journal) = &mut self.journal else {
            return;
        };
        if i >= journal.start {
            return;
        }
        match &self.objs[i] {
            Obj::Symbol(s) => {
                journal.saved.entry(i as u32).or_insert_with(|| {
                    Saved::Symbol(SymbolCells {
                        value: s.value.clone(),
                        function: s.function.clone(),
                        buffer_local_auto: s.buffer_local_auto,
                        alias_of: s.alias_of,
                        special: s.special,
                    })
                });
            }
            Obj::Cons(a, d) => {
                journal
                    .saved
                    .entry(i as u32)
                    .or_insert_with(|| Saved::Cons(a.clone(), d.clone()));
            }
            _ => journal.other = true,
        }
    }

    pub(crate) fn begin_journal(&mut self) {
        self.journal = Some(Journal {
            start: self.objs.len(),
            saved: HashMap::new(),
            cells: HashMap::new(),
            other: false,
        });
    }

    /// Record a change the journal does not see, such as output.
    pub(crate) fn note_effect(&mut self) {
        if let Some(journal) = &mut self.journal {
            journal.other = true;
        }
    }

    /// Whether the object at `id` predates the expansion being journalled.
    pub(crate) fn journals(&self, id: u32) -> bool {
        self.journal
            .as_ref()
            .is_some_and(|j| (id as usize) < j.start)
    }

    /// Watch a lexical cell captured by a closure that predates the expansion.
    pub(crate) fn watch_cell(&mut self, cell: Rc<RefCell<Value>>) {
        if let Some(journal) = &mut self.journal {
            let value = cell.borrow().clone();
            journal
                .cells
                .entry(Rc::as_ptr(&cell) as usize)
                .or_insert((cell, value));
        }
    }

    /// Stop journalling and compare the heap with what was saved.
    pub(crate) fn end_journal(&mut self) -> Expansion {
        let Some(journal) = self.journal.take() else {
            return Expansion::Effectful;
        };
        let cell_changed = |(cell, old): &(Rc<RefCell<Value>>, Value)| !same(&cell.borrow(), old);
        if journal.other || journal.cells.values().any(cell_changed) {
            return Expansion::Effectful;
        }
        let mut replay = Replay::default();
        for (&id, saved) in &journal.saved {
            match (saved, &self.objs[id as usize]) {
                (Saved::Symbol(old), Obj::Symbol(new)) => {
                    if !same_cell(&old.function, &new.function)
                        || old.buffer_local_auto != new.buffer_local_auto
                        || old.alias_of != new.alias_of
                    {
                        return Expansion::Effectful;
                    }
                    if new.special && !old.special {
                        replay.special.push(id);
                    }
                    if !same_cell(&old.value, &new.value) {
                        match &new.value {
                            Some(v) if is_immediate(v) => replay.values.push((id, v.clone())),
                            _ => return Expansion::Effectful,
                        }
                    }
                }
                (Saved::Cons(a, d), Obj::Cons(new_a, new_d)) => {
                    if !same(a, new_a) || !same(d, new_d) {
                        return Expansion::Effectful;
                    }
                }
                _ => return Expansion::Effectful,
            }
        }
        // A symbol the form itself introduced: `(defvar new-variable 1)`. A
        // keyword is special from the moment it is interned.
        for (id, obj) in self.objs.iter().enumerate().skip(journal.start) {
            if matches!(obj, Obj::Symbol(s) if s.special && !s.name.starts_with(':')) {
                replay.special.push(id as u32);
            }
        }
        replay.special.sort_unstable();
        replay.values.sort_unstable_by_key(|(id, _)| *id);
        Expansion::Replayable(replay)
    }
}

fn is_immediate(v: &Value) -> bool {
    matches!(
        v,
        Value::Undef | Value::Bool(_) | Value::Int(_) | Value::Float(_)
    )
}

/// Whether two values are the same object, or the same immediate.
pub(crate) fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Undef, Value::Undef) => true,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Int(a), Value::Int(b)) => a == b,
        (Value::Float(a), Value::Float(b)) => a.to_bits() == b.to_bits(),
        (Value::Obj(a), Value::Obj(b)) => a == b,
        _ => false,
    }
}

/// [`same`] for a cell that may be void.
pub(crate) fn same_cell(a: &Option<Value>, b: &Option<Value>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => same(a, b),
        (None, None) => true,
        _ => false,
    }
}
