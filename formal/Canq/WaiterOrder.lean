/-
# Model of the PI waiter ordering.

Rust source: `kernel_core/src/futex.rs` (`WaiterOrder`).

`WaiterOrder::before` decides futex handoff order: higher effective
priority first, FIFO (smaller ticket) on equal priority.  This file proves
`before` is a strict total order, the foundation for the turnstile
`best()` selection and the priority-inheritance arguments proved in later
modules.

The Rust field widths (`prio : u8`, `ticket : u64`) are deliberately not
part of the model: every law below is width independent.
-/
module

@[expose] public section

namespace Canq

/-- Model of `WaiterOrder { prio: u8, ticket: u64 }`. -/
structure WaiterOrder where
  prio : Nat
  ticket : Nat
deriving DecidableEq, Repr

/-- `WaiterOrder::before`: `self` is handed the futex before `other`. -/
def WaiterOrder.before (a b : WaiterOrder) : Prop :=
  a.prio > b.prio ∨ (a.prio = b.prio ∧ a.ticket < b.ticket)

instance instDecidableBefore (a b : WaiterOrder) : Decidable (a.before b) :=
  inferInstanceAs (Decidable (a.prio > b.prio ∨ (a.prio = b.prio ∧ a.ticket < b.ticket)))

theorem WaiterOrder.before_irrefl (w : WaiterOrder) : ¬ w.before w := by
  intro h
  simp only [WaiterOrder.before] at h
  omega

theorem WaiterOrder.before_asym {a b : WaiterOrder} (h : a.before b) : ¬ b.before a := by
  intro h'
  simp only [WaiterOrder.before] at h h'
  omega

theorem WaiterOrder.before_trans {a b : WaiterOrder} {c : WaiterOrder}
    (hab : a.before b) (hbc : b.before c) : a.before c := by
  simp only [WaiterOrder.before] at hab hbc ⊢
  omega

/-- Two waiters with equal fields are equal. -/
theorem WaiterOrder.ext {a b : WaiterOrder} (h : a.prio = b.prio) (h' : a.ticket = b.ticket) :
    a = b := by
  cases a <;> cases b <;> simp_all

/-- Trichotomy at the field level. -/
theorem WaiterOrder.before_total_fields (a b : WaiterOrder) :
    a.before b ∨ (a.prio = b.prio ∧ a.ticket = b.ticket) ∨ b.before a := by
  simp only [WaiterOrder.before]
  omega

/-- `before` is a strict total order: any two waiters are comparable. -/
theorem WaiterOrder.before_total (a b : WaiterOrder) :
    a.before b ∨ a = b ∨ b.before a := by
  rcases WaiterOrder.before_total_fields a b with h | ⟨h1, h2⟩ | h
  · exact Or.inl h
  · exact Or.inr (Or.inl (WaiterOrder.ext h1 h2))
  · exact Or.inr (Or.inr h)

-- Mirrors the `waiter_order_is_priority_then_fifo` unit test.
example : WaiterOrder.before ⟨24, 9⟩ ⟨8, 1⟩ := by decide
example : WaiterOrder.before ⟨24, 10⟩ ⟨8, 1⟩ := by decide
example : WaiterOrder.before ⟨24, 9⟩ ⟨24, 10⟩ := by decide
example : ¬ WaiterOrder.before ⟨24, 10⟩ ⟨24, 9⟩ := by decide
example : ¬ WaiterOrder.before ⟨8, 1⟩ ⟨8, 1⟩ := by decide

end Canq
