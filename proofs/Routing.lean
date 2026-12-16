import Std

/- Models for the pure decisions in crates/manarouter-relay/src/select.rs.
   Availability, cooldown reset times, and the hedge clock are inputs from Rust.
   The proofs concern these list algorithms. Network I/O and mutable health are outside the model.
   Check with Lean 4.37.0: lean -DwarningAsError=true proofs/Routing.lean
-/

namespace Manarouter

/-- Stable partition using two accumulators, in the order each was written. -/
def splitRoutes (available : α → Bool) (routes ready parked : List α) : List α × List α :=
  match routes with
  | [] => (ready.reverse, parked.reverse)
  | route :: rest =>
    if available route then splitRoutes available rest (route :: ready) parked
    else splitRoutes available rest ready (route :: parked)

theorem splitRoutes_eq_filters (available : α → Bool) (routes ready parked : List α) :
    splitRoutes available routes ready parked =
      (ready.reverse ++ routes.filter available, parked.reverse ++ routes.filter (! available ·)) := by
  induction routes generalizing ready parked with
  | nil => simp [splitRoutes]
  | cons route rest ih =>
    cases h : available route <;> simp [splitRoutes, h, ih, List.append_assoc]

theorem priority_keeps_order (available : α → Bool) (routes : List α) :
    let (ready, parked) := splitRoutes available routes [] []
    ready ++ parked = routes.filter available ++ routes.filter (! available ·) := by
  simp [splitRoutes_eq_filters]

theorem partition_preserves_routes (available : α → Bool) (routes : List α) :
    let (ready, parked) := splitRoutes available routes [] []
    (ready ++ parked).Perm routes := by
  simp only [splitRoutes_eq_filters, List.reverse_nil, List.nil_append]
  exact List.filter_append_perm available routes

def rotateLeft (routes : List α) (counter : Nat) : List α :=
  let shift := counter % routes.length
  routes.drop shift ++ routes.take shift

theorem rotation_preserves_routes (routes : List α) (counter : Nat) :
    (rotateLeft routes counter).Perm routes := by
  unfold rotateLeft
  exact (List.perm_append_comm).trans (List.take_append_drop _ _ ▸ List.Perm.refl _)

theorem round_robin_preserves_routes (available : α → Bool) (routes : List α) (counter : Nat) :
    let (ready, parked) := splitRoutes available routes [] []
    (rotateLeft ready counter ++ parked).Perm routes :=
  ((rotation_preserves_routes _ counter).append_right _).trans (partition_preserves_routes _ _)

def resetOrder (reset : α → Nat) (parked : List α) : List α :=
  parked.mergeSort (fun a b => decide (reset a ≤ reset b))

theorem reset_aware_preserves_routes (available : α → Bool) (reset : α → Nat) (routes : List α) :
    let (ready, parked) := splitRoutes available routes [] []
    (ready ++ resetOrder reset parked).Perm routes :=
  ((List.mergeSort_perm _ _).append_left _).trans (partition_preserves_routes _ _)

theorem equal_resets_keep_operator_order (reset : α → Nat) (parked : List α) (a b : α)
    (tie : reset a = reset b) (ordered : [a, b].Sublist parked) :
    [a, b].Sublist (resetOrder reset parked) := by
  apply List.pair_sublist_mergeSort (le := fun a b => decide (reset a ≤ reset b))
  · intro x y z hxy hyz
    simpa using Nat.le_trans (of_decide_eq_true hxy) (of_decide_eq_true hyz)
  · intro x y
    cases Nat.le_total (reset x) (reset y) with
    | inl h => simp [h]
    | inr h => simp [h]
  · simp [tie]
  · exact ordered

/-- The account ledger reports one spend status per pool, shared by every model in it. -/
inductive Pool where
  | claude | gemini | other
  deriving DecidableEq

def spentPools (spent : Pool → Bool) : List Pool :=
  [Pool.claude, Pool.gemini, Pool.other].filter spent

theorem cached_pool_verdict (spent : Pool → Bool) (pool : Pool) :
    decide (pool ∈ spentPools spent) = spent pool := by
  cases pool <;> cases hc : spent .claude <;> cases hg : spent .gemini <;>
    cases ho : spent .other <;> simp [spentPools, hc, hg, ho]

/-- At the same ledger reading, precomputing account and pool exhaustion preserves eligibility
    for every model, including models without a pool and those refused by the provider report. -/
theorem quota_ordering_eq (accountSpent reportSpent : Bool) (spent : Pool → Bool)
    (pool : Option Pool) :
    (!accountSpent && !(pool.any (fun key => decide (key ∈ spentPools spent))) && !reportSpent) =
      (!accountSpent && !(pool.any spent) && !reportSpent) := by
  cases pool <;> simp [cached_pool_verdict]

/-- The four cases relevant to the hedge. A reply exactly at the deadline is in-window. -/
inductive Outcome where
  | pending | failed | early | late
  deriving DecidableEq

def classify (arrival : Option Nat) (failed : Bool) (window : Nat) : Outcome :=
  match arrival with
  | some elapsed => if elapsed ≤ window then .early else .late
  | none => if failed then .failed else .pending

theorem at_deadline_is_eligible (window : Nat) (failed : Bool) :
    classify (some window) failed window = .early := by simp [classify]

def replied : Outcome → Bool
  | .early | .late => true
  | _ => false

def settled : Outcome → Bool
  | .pending => false
  | _ => true

def firstWhere (ok : Outcome → Bool) (states : List Outcome) (index : Nat) : Option Nat :=
  match states with
  | [] => none
  | state :: rest => if ok state then some index else firstWhere ok rest (index + 1)

def priorityWinner (states : List Outcome) (index : Nat) : Option Nat :=
  match states with
  | [] => none
  | .early :: _ => some index
  | .pending :: _ => none
  | _ :: rest => priorityWinner rest (index + 1)

inductive Decision where
  | waiting | noWinner | resolved (index : Nat)
  deriving DecidableEq

def fallbackDecision (first : Option Nat) (allSettled : Bool) : Decision :=
  match first with
  | some index => .resolved index
  | none => if allSettled then .noWinner else .waiting

/-- The legacy rule: pick the eligible priority winner, then the earliest-ranked reply if expired. -/
def reference (states : List Outcome) (index : Nat) (first : Option Nat) (expired : Bool) :
    Decision :=
  match priorityWinner states index with
  | some winner => .resolved winner
  | none =>
    if expired then fallbackDecision (first.or (firstWhere replied states index))
      (states.all settled)
    else .waiting

/-- The relay's new scan stops searching for eligible winners at the first pending participant. -/
def scan (states : List Outcome) (index : Nat) (first : Option Nat) (expired : Bool) : Decision :=
  match states with
  | [] => if expired then fallbackDecision first true else .waiting
  | .early :: _ => .resolved index
  | .late :: rest => scan rest (index + 1) (first.or (some index)) expired
  | .failed :: rest => scan rest (index + 1) first expired
  | .pending :: rest => if expired then
      fallbackDecision (first.or (firstWhere replied rest (index + 1))) false
    else .waiting

theorem scan_eq_reference (states : List Outcome) (index : Nat) (first : Option Nat)
    (expired : Bool) : scan states index first expired = reference states index first expired := by
  induction states generalizing index first with
  | nil => cases first <;> simp [scan, reference, priorityWinner, firstWhere, Option.or]
  | cons state rest ih =>
    cases state <;> cases first <;>
      simp [scan, reference, priorityWinner, firstWhere, replied, settled, Option.or, ih]

def hedgeDecision (states : List Outcome) (expired : Bool) : Decision :=
  if states.isEmpty then .noWinner else scan states 0 none expired

theorem hedge_eq_reference (states : List Outcome) (expired : Bool) :
    hedgeDecision states expired =
      if states.isEmpty then .noWinner else reference states 0 none expired := by
  simp [hedgeDecision, scan_eq_reference]

example : hedgeDecision [.pending, .early] false = .waiting := by decide
example : hedgeDecision [.pending, .early] true = .resolved 1 := by decide
example : hedgeDecision [.late, .early] true = .resolved 1 := by decide
example : hedgeDecision [.late, .pending, .early] true = .resolved 0 := by decide

#print axioms priority_keeps_order
#print axioms partition_preserves_routes
#print axioms round_robin_preserves_routes
#print axioms reset_aware_preserves_routes
#print axioms equal_resets_keep_operator_order
#print axioms quota_ordering_eq
#print axioms hedge_eq_reference

end Manarouter
