# A recurrence API for `dp-tables`

Contour asks how much more quality a macro can earn while finishing
the craft with the CP and durability left. Here is the decision after
one action.

```rust
gain * (quality(to, cp, progress) + done_if(can_stop))
```

Earn the action's quality. Take the better of continuing from the new
state and ending the macro now, if the action can finish the craft.
Here `cp` is what the macro can still spend, and `progress` is what it
still has to make.

Horizon and Contour run their rules during planning. For each outcome the
planner records the cost, the minimum budget, the amount gained toward
the target and whether the walk can end there. The dense fill reads
packed moves, updates eight demands at a time and divides rows among
threads.

| Solver | How it uses the rule |
| --- | --- |
| [Horizon](#1-horizon) | Reuse two layouts at many prices. Grow each table by one step. |
| [Contour](#2-contour) | Reuse the fill order while trying different progress units and budget widths. |

[Eight standard problems](#eight-standard-problems) use the same notation.

## Reading a rule

Each `Transition { to, edge, gain }` describes one possible outcome.
The edge carries the caller's data. The gain stands for the score the
caller supplies later with `earns`. In max-plus arithmetic `*` adds
scores and `+` chooses the larger score. The other examples abbreviate
`dp_tables` as `dp`.

| Expression | Meaning |
| --- | --- |
| `moves.best(\|a\| ...)` | Maximize over the node's moves. A paired move contributes its worse outcome. |
| `a.gain * rest` | Add this outcome's score to the value of the continuation. |
| `next(a.to, left, need)` | Read the destination with this remaining budget and demand. |
| `+ done_if(finish)` | Also allow a walk to end on this outcome with zero additional score. |
| `one() + moves.best(...)` | Allow stopping before taking a move, even at a node with no moves. |
| `budget.require(n) - spent` | Require at least `n` before the move and deduct `spent`. A negative spend is a refund. |
| `need.saturating_sub(amount)` | Reduce the demand, flooring it at zero. |

The closure receives symbols. A test such as `left.is_zero()` describes
a condition on the filled cells. Use `&` to combine it with another test
or a Boolean from the edge. Rust's `&&` would require a runtime `bool`.

## Crafting solvers

[The Tropical solver](../raphael-solver/src/tropical/mod.rs) gives
one context both rules. First look for the shortest macro that reaches
max quality. If Horizon gives up, search all lengths with
Contour. Replay the winning macro in the simulator.

```rust
let mut context = SolveContext::with_bounds(
    self.settings,
    &self.interrupt_signal,
    ProgressReporter::new(&*self.progress_callback),
    horizon::reward_in_exact_steps,
    contour::quality_with_cp_and_durability,
)?;
let stats = &mut self.last_solve_runtime_stats;
let winner = match horizon::shortest_at_max_quality(&context, stats) {
    Ok(solution) => solution,
    Err(NoAnswer::GaveUp(reason)) => {
        log::info!("Horizon gave up: {reason:?}");
        contour::best_at_any_length(&mut context, stats)?
    }
    Err(NoAnswer::Failed(error)) => return Err(error),
};
let actions = context.replay(winner)?;
```

Horizon can ask for an estimate, build Contour's table, or leave it
for Contour. [The solve context](../raphael-solver/src/tropical/solve_context.rs)
keeps the plan or the filled bound across the handoff. After Horizon
releases its private tables, Contour can retry a failed allocation.

### 1. Horizon

[Horizon](../raphael-solver/src/tropical/horizon/mod.rs) tries lengths
in increasing order. Before each attempt it decides whether to build
Contour's bound. It gives up if that bound rules out max quality, or if
the search stalls with it. It skips lengths ruled out by the price
tables. At the first length that works, the fastest finish wins.

```rust
fn solve(&mut self, stats: &mut Statistics) -> Result<Solution, NoAnswer> {
    let mut previous = None;
    for steps in self.bound.candidate_lengths() {
        let quality_bound = self.prepare_quality_bound(steps, previous, stats)?;
        if quality_bound.is_some_and(|bound| !bound.root_may_reach_max_quality()) {
            return Err(Reason::MaxQualityOutOfReach.into());
        }
        if self.check_length(steps, stats)? == Verdict::Impossible {
            previous = None;
            continue;
        }
        match self.fastest_finish(steps, quality_bound, stats)? {
            AtLength::Fastest(winner) => return Ok(winner),
            AtLength::Stalled => return Err(Reason::SearchStalled.into()),
            AtLength::Exhausted(counts) => previous = Some(counts),
        }
    }
    Err(Reason::NoLengthLeft.into())
}
```

[The search at one length](../raphael-solver/src/tropical/horizon/length.rs)
starts with the empty macro. It expands prefixes until the frontier is
exhausted, so a faster macro at that length can still win.

#### Record the transitions

Usually the demand is progress and the reward is quality. Horizon can
also demand quality and maximize progress. The [projection](../raphael-solver/src/tropical/horizon/reward_in_steps/state.rs)
chooses which quantity to subtract from the demand. The same recurrence
handles both choices.

```rust
pub(super) fn reward_in_exact_steps(
    graph: &Graph<Template, Edge>,
    demand: u16,
) -> Result<Recurrence<Template, Edge>, BuildError> {
    dp_tables::all(graph)
        .budget(MAX_HORIZON.into())
        .demand(demand)
        .max_plus(|actions, steps, demand_left, reward| {
            actions.best(|Transition { to, edge, gain }| {
                let steps = steps - edge.steps;
                let demand_left = demand_left.saturating_sub(edge.toward_demand);
                let can_stop = steps.is_zero() & demand_left.is_zero() & edge.can_end;
                gain * (reward(to, steps, demand_left) + done_if(can_stop))
            })
        })
}
```

[Horizon's graph](../raphael-solver/src/tropical/horizon/reward_in_steps/template_graph.rs)
groups different ways of taking a step. All tables at different prices
can share the resulting layout.

```rust
let exact = reward_in_exact_steps(&graph, demand)?
    .layout(&scratch)?
    .move_storage(MoveStorage::SharedShape)?;
```

Every action spends at least one step. If a two-step action cannot end
the craft, the planner requires three steps to take it. It still spends
only two. The finish condition supplies enough information to derive
this once.

#### Change the prices

When durability is free, Waste Not has no value. Horizon can use the
state without it as a representative. That state must be worth at
least as much at **every price** used with this layout. Debug builds
check the move comparison when scoring.

```rust
let free_durability = exact.stand_in(|node| Template {
    buffs: node.buffs.with_waste_not(0),
    ..*node
})?;
```

At each price, `TemplateGraph::for_prices` selects one of these layouts.

```rust
let shape = graph.for_prices(price);
let plan = shape.earns(Points, |edge| {
    let worths = edge.changes(&graph.changes).iter().map(|&change| price.worth(change));
    worths.max().expect("every edge has a change") - UNIT * edge.less_value()
})?;
let mut table = plan.into_growing()?;
table.extend_to(steps, stop)?;
```

Each edge retains its own slice of changes. Different prices may favor
different changes. All price tables for a layout share the packed
transitions. Each table owns its weights and cells.

#### Read eight bounds

[Horizon](../raphael-solver/src/tropical/horizon/reward_in_steps/remaining_steps.rs) resolves
places for the two layouts and each possible loss when it freezes the
lookup. One place can be reused across prices within its layout.

```rust
let row = table.row(place, steps_left);
let scores = row.upper8(progress_left, NO_WALK);
```

The solver uses `row.cells_x8(progress_left)` when it can also do the
arithmetic on the raw `Points` representation. It adds the credit for
remaining resources, keeps the tightest bound across prices and stops
as soon as every lane is excluded. A place from the wrong layout can
give a wrong answer. The inner loop checks identity in debug builds.

#### Measure progress at four CP prices

[Horizon’s second table](../raphael-solver/src/tropical/horizon/progress_bound.rs)
has no demand. Stopping at any time earns zero additional progress.

```rust
let table = dp_tables::all(graph)
    .budget(DEFAULT_HORIZON.into())
    .max_plus(|actions, steps, progress| {
        one()
            + actions.best(|Transition { to, edge, gain }| {
                gain * progress(to, steps - edge.steps)
            })
    })?
    .layout(&Scratch {
        bytes: TABLE_BYTES,
        stop,
    })?
    .earns(FourPoints, |edge| terms.score(edge))?
    .reserve()?
    .fill(stop)?;
```

Each of the four components gets its own maximum. Different actions can
win at different prices.

### 2. Contour

[Contour](../raphael-solver/src/tropical/contour/mod.rs) values remaining
durability at the cost of repairing it. It also credits certain buffs.
The resulting `pooled_cp` is measured in units of two CP. The macro may
finish with CP left in that pool.

```rust
pub(super) fn quality_with_cp_and_durability(
    graph: &Graph<Template, PooledEdge>,
    pooled_cp: u16,
    progress: i32,
) -> Result<Recurrence<Template, PooledEdge>, BuildError> {
    dp_tables::from_root(graph)
        .budget(pooled_cp)
        // For a refund, turns_left must fall by more than the CP returned.
        .fill_order(|state, cp| cp + state.turns_left())
        .demand(progress)
        .max_plus(|actions, cp, progress, quality| {
            actions.best(|Transition { to, edge, gain }| {
                let cp = cp.require(edge.min_cp) - edge.cost;
                let progress = progress.saturating_sub(edge.progress);
                let can_stop = progress.is_zero() & edge.can_end;
                gain * (quality(to, cp, progress) + done_if(can_stop))
            })
        })
}
```

The search obtains this bound once. It starts at the empty macro,
expands the most promising prefixes at each length, then doubles the
width for the prefixes still waiting. If no table fits, the quality cap
is still a valid upper bound and the search starts at full width.

```rust
fn solve(
    context: &SolveContext<'_>,
    stats: &mut Statistics,
) -> Result<Option<Solution>, SolverException> {
    let quality = context.get_or_build_quality_bound(stats)?;
    let mut search = BeamSearch::from_root(context, quality)?;
    let mut beam_width = search.initial_width();
    let mut best = None;
    while search.has_waiting_labels() {
        best = search.run(beam_width, best, stats)?;
        beam_width = beam_width.saturating_mul(TWICE);
    }
    Ok(best)
}
```

Each run of the [beam search](../raphael-solver/src/tropical/contour/beam_search.rs)
takes the best macro so far and returns it or a better one.

```rust
pub fn run(
    &mut self,
    beam_width: NonZeroUsize,
    mut best: Option<Solution>,
    stats: &mut Statistics,
) -> Result<Option<Solution>, SolverException> {
    self.pending = Pending::new(self.context.memory());
    let root_bound = self.quality_bound.root_bound();
    while let Some(layer) = self.next_length(beam_width, best.as_ref())? {
        let depth = layer.depth();
        let score_to_beat = self.score_to_beat(best.as_ref());
        let beam = self
            .search_queue
            .take_best(layer, beam_width, score_to_beat, root_bound)?;
        best = self.expand(&beam, depth, best, stats)?;
    }
    Ok(best)
}
```

`BeamSearch::expand` passes the bound to [the expansion](../raphael-solver/src/tropical/contour/expand.rs).
For an unfinished macro, the expansion uses the batch lookup if available
and `self.quality_bound.upper(state)` otherwise. It keeps the smaller of
the parent's and child's bounds. A completed macro uses its simulated
quality. A prefix that cannot beat the incumbent can be discarded.

#### Build the bound once

[The graph builder](../raphael-solver/src/tropical/contour/quality_bound/template_graph.rs)
merges equal nodes once in adversarial mode. `from_root` requests the
positions a walk from the root can read. The planner groups states to
estimate reachable progress ranges and orders nodes for locality.

```rust
let quality = quality_with_cp_and_durability(&graph, pooled_cp, progress)?
    .reach_group(|state| state.buffs.strip_quality_effects())?
    .node_order(|state| (state.unreliable_level, state.buffs.into_bits()))?;
```

#### Fill order

`budget(n)` defaults to increasing remaining budget. The optional
`fill_order` adds a node offset to it. Every outcome must satisfy

```text
offset(child) - spent < offset(parent)
```

A free move requires a strictly smaller offset. A refund of three units
requires a drop of at least four. [Contour's offset](../raphael-solver/src/tropical/template_graph/mod.rs)
counts turns, combos, guard turns, a possible loss and remaining charges.
The planner checks the actual rounded spend and returns
`Refusal::WrongOrder { from, to }` with the two indices in graph order.
Exact spending requires positive costs and zero offsets.

#### Fit the table

[The solver chooses the order of trials](../raphael-solver/src/tropical/contour/quality_bound/select.rs).
Each `layout_at` rounds the target and each move's contribution up to
whole units. The costs, order and reachable budgets stay fixed. Check
the minimum cell footprint before paying to score a candidate.

```rust
for unit in progress_units {
    let layout = quality.layout_at(unit, &scratch)?;
    if layout.cell_bytes::<Capped>(most_shared)? > limit {
        continue;
    }
    let plan = layout.earns(Capped { cap: max_quality }, |edge| edge.quality)?;
    for width in (1..=most_shared.get()).filter_map(NonZeroUsize::new) {
        let candidate = plan.clone().share_budgets(width)?;
        let estimate = candidate.estimate();
        if estimate.peak_bytes <= limit {
            return Ok((unit, candidate));
        }
    }
}
```

Horizon can compare the estimated work with the cost of continuing its
own search before reserving any cells. The estimate includes fill buffers
and moves. Contour counts the node map separately. The solver also tries
the next candidate when allocation is refused. It propagates cancellation.

#### Read eight different positions

The solver retains the chosen units. It converts the eight budgets and
demands together before the lookup. Each lane can have its own place.

**Use the same units when building and reading the table.** With
target 20 and step 10, a remaining demand of 10 requires column 1.
Passing 10 selects column 2 after clamping. A move covering 10 can then
appear unable to finish. Contour keeps the selected unit with the table
and rounds the remaining progress up in both lookup paths.

```rust
let earns = table.upper8(places, budgets, demands, NO_WALK);
```

If no lane has an uncertain loss, all eight use the same place. Otherwise
Contour reads only the applicable loss cases and adds the appropriate
credit to each. Those decisions use the solver's model.

### Adversarial mode

The graph records a single move with two possible outcomes.

```rust
out.worst_of([(normal_state, normal_edge), (poor_state, poor_edge)]);
```

The rule describes each outcome once. The packed move retains the pair.
For alternatives worth 6 and `min(10, 4)`, the bound is 6. Treating the
two outcomes as independent choices would give 10. Either outcome of a
pair can make that move impossible.

## Eight standard problems

These examples use the same stored graph, rule and scoring stages. For
brevity they assume a shared `scratch`, a `MemoryBudget` called `memory`,
a cancellation flag `stop` and inputs within the numeric limits. For a one-off problem, finish any
`plan` below with `plan.reserve()?.fill(stop)?`.

Each move has one destination or two possible outcomes of which the
worse counts. A recurrence that adds the answers of two independent
subproblems, such as matrix chain multiplication, needs a different
representation.

### 3. Coin change

A node needs no state besides the remaining amount. Every coin costs
its face value and scores −1. The maximum score is the negative of
the fewest coins. An amount of zero is already solved before taking a
coin. `done_if` below allows stopping only **after** a move.

```rust
let graph = Graph::explore((), 1, &memory, stop, |(), out| {
    for &coin in coins {
        out.to((), coin);
    }
})?;
let plan = dp::all(&graph)
    .budget(amount)
    .max_plus(|moves, amount, change| {
        moves.best(|a| {
            let left = amount - *a.edge;
            a.gain * (change((), left) + done_if(left.is_zero()))
        })
    })?
    .layout(&scratch)?
    .earns(Points, |_| -1)?;
```

### 4. Diet

Maximize taste subject to a spending limit and a minimum protein
intake. Once enough protein is covered the next food may still improve
the score.

```rust
let graph = Graph::explore((), 1, &memory, stop, |(), out| {
    for &food in foods {
        out.to((), food);
    }
})?;
let plan = dp::all(&graph)
    .budget(money)
    .demand(protein)
    .max_plus(|moves, cash, need, taste| {
        moves.best(|a| {
            let left = cash - a.edge.price;
            let need = need.saturating_sub(a.edge.protein);
            a.gain * (taste((), left, need) + done_if(need.is_zero()))
        })
    })?
    .layout(&scratch)?
    .earns(Points, |food| food.taste)?;
```

### 5. Knapsack

At item `i`, skip it or take it. Both choices leave one fewer item,
so even a free skip moves to an earlier layer. Each item can be taken
at most once.

```rust
let count = u16::try_from(items.len()).map_err(|_| Refusal::TooLarge)?;
let graph = Graph::explore(0_u16, items.len() + 1, &memory, stop, |i, out| {
    if let Some(&item) = items.get(usize::from(i)) {
        out.to(i + 1, (0, 0));
        out.to(i + 1, item);
    }
})?;
let plan = dp::from_root(&graph)
    .budget(capacity)
    .fill_order(|i, room| room + (count - i))
    .max_plus(|moves, room, value| {
        one() + moves.best(|a| {
            let &(weight, _) = a.edge;
            a.gain * value(a.to, room - weight)
        })
    })?
    .layout(&scratch)?
    .earns(Points, |&(_, value)| value)?;
```

### 6. Edit distance

A choice of prefixes of lengths `i` and `j` leaves three options.
Delete the last byte of the first prefix, insert the last byte of the
second, or match the last bytes and pay one for a substitution when
they differ. Each choice reduces `i + j`.

```rust
let root = (a.len(), b.len());
if a.len().saturating_add(b.len()) > usize::from(u16::MAX) {
    return Err(Refusal::TooLarge.into());
}
let graph = Graph::explore(root, usize::MAX, &memory, stop, |(i, j), out| {
    if i > 0 {
        out.to((i - 1, j), 1);
    }
    if j > 0 {
        out.to((i, j - 1), 1);
    }
    if i > 0 && j > 0 {
        let substitution = i32::from(a[i - 1] != b[j - 1]);
        out.to((i - 1, j - 1), substitution);
    }
})?;
let plan = dp::from_root(&graph)
    .budget(0)
    .fill_order(|(i, j), b| b + (i + j) as u16)
    .max_plus(|moves, b, similarity| {
        moves.best(|a| {
            let done = a.to == (0, 0);
            a.gain * (similarity(a.to, b - 0) + done_if(done))
        })
    })?
    .layout(&scratch)?
    .earns(Points, |&edits| -edits)?;
```

Negate the root score to get the distance. For two empty inputs, return
zero immediately. The length check keeps the offset within `u16`.
The awkward `b - 0` shows where a future rank-only rule could
improve the notation.

### 7. Trading with a cooldown

The budget counts purchases. Selling leads to a compulsory rest day.
Every edge advances the day, including the moves that cost no trades.
Prices are nonnegative, so there is no advantage to ending with an
unsold share.

```rust
use Hand::{Empty, Rest, Share};

let days = u16::try_from(prices.len()).map_err(|_| Refusal::TooLarge)?;
let graph = Graph::explore((0_u16, Empty), usize::MAX, &memory, stop, |(day, hand), out| {
    let Some(&price) = prices.get(usize::from(day)) else { return };
    let tomorrow = day + 1;
    match hand {
        Empty => {
            out.to((tomorrow, Empty), (0, 0));
            out.to((tomorrow, Share), (1, -price));
        }
        Share => {
            out.to((tomorrow, Share), (0, 0));
            out.to((tomorrow, Rest), (0, price));
        }
        Rest => out.to((tomorrow, Empty), (0, 0)),
    }
})?;
let plan = dp::from_root(&graph)
    .budget(trades)
    .fill_order(|(day, _), trades| trades + (days - day))
    .max_plus(|moves, trades, profit| {
        one() + moves.best(|a| a.gain * profit(a.to, trades - a.edge.0))
    })?
    .layout(&scratch)?
    .earns(Points, |&(_, cash)| cash)?;
```

### 8. Egg drops

For each floor, the egg either breaks or survives. Both outcomes must
succeed within the remaining drops. The search chooses the floor and
the adversary chooses the outcome.

```rust
let graph = Graph::explore((eggs, floors), usize::MAX, &memory, stop, |(eggs, floors), out| {
    if eggs > 0 {
        for k in 1..=floors {
            out.worst_of([((eggs - 1, k - 1), ()), ((eggs, floors - k), ())]);
        }
    }
})?;
let table = dp::all(&graph)
    .budget(floors.into())
    .max_plus(|moves, drops, solve| {
        moves.best(|a| {
            let done = a.to.1 == 0;
            a.gain * (solve(a.to, drops - 1) + done_if(done))
        })
    })?
    .layout(&scratch)?
    .earns(Points, |_| 0)?
    .reserve()?
    .fill(stop)?;
```

With no floors, return zero drops immediately. Otherwise, scan budgets
from one to the number of floors for the first `Bound::AtMost(0)`
at the root. This is a feasibility problem. Every successful walk
scores zero. The full layout answers each of those queries.

### 9. Electric car

Battery charge has a ceiling. Put it in the node so a full battery
cannot charge again. Use time as the budget. Each drive or unit of
charging spends positive time.

```rust
let root = (0, full);
let graph = Graph::explore(root, usize::MAX, &memory, stop, |(town, battery), out| {
    for road in roads.iter().filter(|r| r.from == town && r.energy <= battery) {
        out.to((road.to, battery - road.energy), road.time);
    }
    if battery < full && has_charger(town) {
        out.to((town, battery + 1), 1);
    }
})?;
let plan = dp::all(&graph)
    .budget(latest)
    .max_plus(|moves, time, arrive| {
        moves.best(|a| {
            let done = a.to.0 == goal;
            a.gain * (arrive(a.to, time - *a.edge) + done_if(done))
        })
    })?
    .layout(&scratch)?
    .earns(Points, |_| 0)?;
```

Return zero if already at the goal. Otherwise look for the first
feasible time, just as with egg drops.

### 10. Courier

Pay the toll before collecting a fee for the first visit to a town.
The fee can exceed the toll. Each town appears at most once in the
remaining fees, which gives a fill order when every toll is positive.

```rust
let graph = Graph::explore((0_usize, 1_u32), usize::MAX, &memory, stop, |(town, seen), out| {
    for (to, &(fee, points)) in towns.iter().enumerate() {
        if town == to { continue; }
        let bit = 1_u32 << to;
        let (fee, points) = if seen & bit == 0 { (fee, points) } else { (0, 0) };
        out.to((to, seen | bit), (tolls[town][to], fee, points));
    }
})?;
let plan = dp::from_root(&graph)
    .budget(cash)
    .fill_order(|(_, seen), cash| cash + fees_left(seen))
    .max_plus(|moves, cash, points| {
        one() + moves.best(|a| {
            let &(toll, fee, _) = a.edge;
            let left = cash.require(toll) - (toll - fee);
            a.gain * points(a.to, left)
        })
    })?
    .layout(&scratch)?
    .earns(Points, |&(_, _, points)| points)?;
```

Here `fees_left(seen)` sums the fees of unvisited towns. With this
offset, the layer falls by exactly the toll on every move. The example
uses at most 32 towns with nonnegative fees whose sum fits in `u16`.

## Rust types

[The recording code](src/recurrence.rs) uses Rust operators and concrete
types. There is no generated code or expression tree. These are the
important signatures, with some bounds and lifetimes elided.

```rust
pub fn all<N: Node, E>(graph: &Graph<N, E>) -> Domain<'_, N, E>;
pub fn from_root<N: Node, E>(graph: &Graph<N, E>) -> Domain<'_, N, E>;

pub struct Transition<'a, N, E> {
    pub to: N,
    pub edge: &'a E,
    pub gain: Reward,
}

impl<'g, N: Node, E> Domain<'g, N, E> {
    pub fn budget(self, limit: u16) -> Budgeted<'g, N, E, impl Fn(&N) -> u16>;
}

impl<'g, N: Node, E, K> Budgeted<'g, N, E, K> {
    pub fn fill_order(self, layer: impl Fn(N, OrderBudget) -> Layer)
        -> Budgeted<'g, N, E, impl Fn(&N) -> u16>;

    pub fn demand(self, amount: impl Into<i32>) -> Budgeted<'g, N, E, K, i32>;

    pub fn max_plus<F: Completion>(
        self,
        rule: impl Fn(Alternatives<'_, N, E>, Budget,
                      fn(N, Remaining) -> Continuation<N>) -> Best<'_, F> + Sync,
    ) -> Result<Recurrence<N, E>, BuildError>;
}

impl<N: Node, E, K> Budgeted<'_, N, E, K, i32> {
    pub fn max_plus<const EXACT: bool>(
        self,
        rule: impl Fn(Alternatives<'_, N, E>, Budget, Demand,
                      fn(N, Remaining, Demand) -> Continuation<N>)
                      -> Best<'_, Stop<EXACT>> + Sync,
    ) -> Result<Recurrence<N, E>, BuildError>;
}

impl<N: Node, E> Recurrence<N, E> {
    pub fn layout(&self, scratch: &Scratch) -> Result<Shape<N, E>, BuildError>;
    pub fn layout_at(&self, step: i32, scratch: &Scratch)
        -> Result<Shape<N, E>, BuildError>;
}

impl<N, E> Shape<N, E> {
    pub fn earns<C: Encoding>(&self, cells: C, score: impl Fn(&E) -> C::Score + Sync)
        -> Result<Plan<N, C>, BuildError>;
}
```

- `Budgeted`'s last type parameter selects a rule with or without
  demand. Both produce the same `Recurrence<N, E>`.
- A continuation can take a stop condition. Multiplying it by
  `a.gain` produces a `Term`. A term cannot take a second weight.
- The type of the stop condition determines whether a walk must spend
  the entire budget. It works even when a node has no outgoing moves.
- The planner checks that the child and edge match the current outcome
  and that the stop test agrees with the continuation. An inconsistent
  rule returns `Refusal::InvalidRule { node }`.
- `moves.best` visits every outcome of the current node once. Its
  closure cannot filter or introduce transitions. Express those choices
  when building the graph.

## What runs when

| Stage | Work | Reuse |
| --- | --- | --- |
| Graph | Discover nodes and group outcomes into moves. | Across questions with different budgets, costs and scores. |
| `max_plus` | Record the rule, check the order and determine reachable budgets. | Across demand units and scores. |
| `layout` or `layout_at` | Determine demand ranges and row locations. | Across scores. |
| `earns` | Encode the score of each outcome and prepare a plan. | Across storage widths. |
| `estimate` | Report cells, peak table bytes and work. | Requires no cell allocation. |
| `reserve` and `fill` | Allocate the table and compute its bounds. | The search can release the graph first. |
| `into_growing` | Keep the moves and extend on demand. | Reuse earlier layers as the budget grows. |

The graph keeps the `MemoryBudget` that it was explored with, and every
later stage takes its memory from there. Lists and cells are counted
exactly, and hash maps with an upper estimate. A stage that does not fit
returns `Refusal::OutOfMemory`. `Scratch::bytes` is a smaller limit for the
temporary work of one layout, which then returns `Refusal::TooLarge`, so
that a solver can try a smaller table.

Nodes and edges cannot own memory that is not counted. Some things are not
counted: the results of a batch until their moves are in the graph, a few
numbers for each amount of budget while a plan is made or a table is
filled, and two bytes for each row while `reserve` runs.

The recorder reserves one contiguous vector for all outcomes. Its
entries follow the graph's edge numbering. Unit demand resolution
shares this vector. Coarser resolutions materialize a rounded copy.
The [planner](src/shape.rs) and the fill do not depend on the rule
closure.

[The encoding](src/cells.rs) determines the cell, weight and score
types at compile time. `Points` stores signed scores, `Capped` uses
16-bit cells with a ceiling and `FourPoints` maximizes four signed
scores independently. [Lookups](src/table.rs) return `Bound::Unknown`
when information is missing and `Bound::NoWalk` only when completion
is impossible. A numeric lookup maps an unknown bound to the
encoding's maximum and an impossible walk to the supplied sentinel.

## Trying it

The runnable [Horizon](examples/horizon.rs), [progress](examples/durability.rs)
and [Contour](examples/contour.rs) examples use a small model. The solver
uses the same API with its own graphs and search.

```text
cargo run --release -p dp-tables --example horizon
cargo run --release -p dp-tables --example durability
cargo run --release -p dp-tables --example contour
cargo test -p dp-tables --lib tests::recurrence
```
