/// <reference types="node" />
import assert from "node:assert/strict"

import type { Metrics, Node } from "./api.ts"
import { busiest, deployed, due, fleet, live, monthly, residual, serving, today } from "./stats.ts"

const metrics = (cpu: number, rx = 0, tx = 0): Metrics => ({
  uptime: 100, cpu, load: [0, 0, 0],
  mem_total: 0, mem_used: 0, swap_total: 0, swap_used: 0,
  disk_total: 0, disk_used: 0,
  net_rx: rx, net_tx: tx, total_rx: 0, total_tx: 0, month_rx: 0, month_tx: 0,
  tcp: 0, udp: 0, procs: 0,
})

const node = (patch: Partial<Node>): Node => ({
  id: 1, name: "n", sort: 0, public: true, online: true, country: "", last_seen: 0,
  metrics: null, os: "", kernel: "", arch: "", virt: "none", cpu_name: "", cpu_cores: 1,
  mem_total: 0, swap_total: 0, disk_total: 0, agent_version: "",
  price: 0, currency: "CNY", billing_cycle: "monthly", expires_at: null,
  traffic_limit: 0, traffic_mode: "sum", traffic_reset_day: 1,
  total_rx: 0, total_tx: 0, month_rx: 0, month_tx: 0, month_start: "", day_rx: 0, day_tx: 0,
  ...patch,
})

// Online is the count of nodes that are reporting, not of nodes that never left.
assert.deepEqual(fleet([node({ online: true }), node({ online: true }), node({ online: false })]),
  { total: 3, online: 2, offline: 1 })
assert.deepEqual(fleet([]), { total: 0, online: 0, offline: 0 })
console.log("the fleet counts what is up")

// What a visitor is shown. A node whose agent never connected has no shape and no
// figures, so it is not drawn at all -- and the summary above the cards folds over
// the same list, or the page would say it is about one machine more than it shows.
const reported = node({ id: 1, cpu_cores: 4, online: true })
const never = node({ id: 2, cpu_cores: 0, mem_total: 0, online: false })
assert.equal(deployed(reported), true, "a machine that reported has a shape")
assert.equal(deployed(never), false, "one that never did has none")
assert.deepEqual(serving([reported, never]).map((n) => n.id), [1], "only the reported one is drawn")
assert.deepEqual(fleet(serving([reported, never])), { total: 1, online: 1, offline: 0 })
console.log("the page shows the machines that have reported")

// Busiest is the peak, not the average, and a node that stopped reporting is not
// a candidate however high its last figure was.
assert.equal(busiest([node({ name: "a", metrics: metrics(12) }), node({ name: "b", metrics: metrics(91) }),
  node({ name: "c", online: false, metrics: metrics(99) })])?.node.name, "b")
assert.equal(busiest([node({ online: false, metrics: metrics(99) })]), null)
console.log("the busiest node is the peak of those still reporting")

// Today's counters outlive a disconnect -- the hub keeps them -- so an offline
// node still contributes. Throughput does not: it is a live figure.
const day = [node({ day_rx: 100, day_tx: 10 }), node({ online: false, day_rx: 5, day_tx: 1 })]
assert.deepEqual(today(day), { rx: 105, tx: 11 })
assert.deepEqual(live([node({ metrics: metrics(1, 8, 2) }), node({ online: false, metrics: metrics(1, 99, 99) })]),
  { rx: 8, tx: 2 })
assert.deepEqual(live([]), { rx: 0, tx: 0 })
console.log("today keeps counting while throughput does not")

// 40 a month with 15 days left is 20; a plan already past its date is worth 0
// rather than a negative amount; a one-off purchase has no period to prorate.
const plans = [
  node({ price: 40, billing_cycle: "monthly", expires_in: 15 }),
  node({ price: 60, billing_cycle: "monthly", expires_in: 30 }),
  node({ price: 40, billing_cycle: "monthly", expires_in: -5 }),
]
// 78.90 yuan of prepaid time, drawn as dollars at the rate the page carries.
assert.deepEqual(residual(plans), { usd: 11.84, counted: 3, left: 0 })
assert.deepEqual(residual([node({ price: 100, billing_cycle: "once", expires_in: 300 })]), null)
assert.deepEqual(residual([node({ price: 0, expires_in: 300 })]), null)
// An annual plan prorates over its own 365 days: not over a month, and not over
// the 360 that twelve thirty-day months would give. A plan renewed this morning
// is worth exactly what was paid for it.
assert.equal(residual([node({ price: 360, billing_cycle: "yearly", expires_in: 90 })])?.usd, 13.32)
assert.equal(residual([node({ price: 365, currency: "USD", billing_cycle: "yearly", expires_in: 365 })])?.usd, 365)
console.log("remaining value prorates the time that is left over a calendar year")

// Money paid further out than one cycle is worth further out: three years bought
// up front on an annual plan leaves more than a year's price, and the card says
// so instead of capping at what one cycle cost.
assert.equal(residual([node({ price: 365, currency: "USD", billing_cycle: "yearly", expires_in: 900 })])?.usd, 900)
// A date past the century mark is not a period anyone bought: it counts as the
// price paid, not as three hundred years of a yearly plan.
assert.equal(residual([node({ price: 365, currency: "USD", billing_cycle: "yearly", expires_in: 100_000 })])?.usd, 365)
console.log("a plan dated further out than one cycle is worth more than one cycle")

// Three currencies, one figure: 60 yuan, 20 euro and 30 dollars are 8.88, 22.11
// and 29.59 -- the card answers "what is left", which a per-currency listing does
// not.
assert.deepEqual(
  residual([
    node({ price: 30, expires_in: 30 }),
    node({ price: 30, expires_in: 30 }),
    node({ price: 20, currency: "EUR", expires_in: 30 }),
    node({ price: 30, currency: "USD", expires_in: 30 }),
  ]),
  { usd: 60.58, counted: 4, left: 0 },
)
console.log("every currency is converted before it is added")

// A currency the table cannot place is left out and counted, rather than priced
// at par: the total would otherwise contain a number nobody quoted.
assert.deepEqual(residual([node({ price: 30, currency: "XYZ", expires_in: 30 })]), null)
assert.deepEqual(
  residual([node({ price: 30, expires_in: 30 }), node({ price: 30, currency: "XYZ", expires_in: 30 })]),
  { usd: 4.44, counted: 1, left: 1 },
)
console.log("an unpriced currency is counted, not guessed")

// What the fleet costs a month, read from the other end of the same rate: a
// monthly plan costs its whole price. Halfway through the cycle 14.79 of it is
// left, not 15 -- a month is 30.42 days here, the same average [cycleDays] uses
// everywhere else, so the two figures are one rate and not two.
const monthlyPlan = node({ price: 30, currency: "USD", expires_in: 15 })
assert.equal(monthly([monthlyPlan])?.usd, 30)
assert.equal(residual([monthlyPlan])?.usd, 14.79)
// A cycle is divided by its own months, so the two figures cannot disagree: a
// year at 365 costs 30.42 a month, and the same plan bought for three years at
// 90 costs 2.50.
assert.equal(monthly([node({ price: 365, currency: "USD", billing_cycle: "yearly" })])?.usd, 30.42)
assert.equal(monthly([node({ price: 90, currency: "USD", billing_cycle: "36m" })])?.usd, 2.5)
console.log("a month of a plan is its price apart by the months it was bought for")

// Plenty of plans are priced and cycled but never dated: `residual` has nothing
// to prorate and drops them, while they are still a bill every month.
assert.equal(residual([node({ price: 30, currency: "USD" })]), null)
assert.equal(monthly([node({ price: 30, currency: "USD" })])?.usd, 30)
console.log("an undated plan costs its month even though it is worth nothing yet")

// The same exclusions as the estimate: a one-off purchase has no month to be
// billed in, an unpriced machine is not a bill, and an unplaceable currency is
// counted rather than converted at a guess.
assert.equal(monthly([node({ price: 100, billing_cycle: "once" })]), null)
assert.equal(monthly([node({ price: 0 })]), null)
assert.equal(monthly([]), null)
assert.deepEqual(
  monthly([node({ price: 30, currency: "USD" }), node({ price: 30, currency: "XYZ" })]),
  { usd: 30, counted: 1, left: 1 },
)
console.log("the monthly figure excludes what the estimate excludes")

// A plan expiring on the boundary is inside the window; one day later is not.
assert.deepEqual(due([node({ expires_in: 30 }), node({ expires_in: 31 }), node({ expires_in: -3 }),
  node({ expires_at: null })]), { soon: 1, expired: 1 })
assert.deepEqual(due([node({ expires_at: "2020-01-01" })]), { soon: 0, expired: 1 })
console.log("expiry inside thirty days, and expiry already past, are counted apart")
