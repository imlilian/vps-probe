/**
 * The overview's arithmetic, apart from the component that draws it: every figure
 * on that row is a fold over the same pushed list, and a fold is worth being able
 * to call from a test without a browser.
 *
 * Everything here follows the hub's own definitions rather than recomputing them:
 * `day_rx`/`day_tx` are the hub's daily counters, `expires_in` is its calendar,
 * `month_used` its metering rule. The only thing invented here is the remaining
 * value, which no hub field carries.
 */
import type { Node } from "./api.ts"
import { cycleDays, cycleMonths, daysUntil } from "./format.ts"
import { toUSD } from "./rates.ts"

/**
 * This period's usage as the plan meters it. The hub computes it; the switch
 * below serves only a hub from before `month_used`. Lives here rather than in
 * the node card because the detail page's quota card asks the same question and
 * must get the same answer.
 */
export function monthUsage(node: Node): number {
  if (typeof node.month_used === "number") return node.month_used
  const { month_rx: rx, month_tx: tx } = node
  switch (node.traffic_mode) {
    case "up":
      return tx
    case "down":
      return rx
    case "max":
      return Math.max(rx, tx)
    default:
      return rx + tx
  }
}

/**
 * Days left on a plan, on the hub's calendar when it sends one.
 *
 * Exported because the list's expiry sort asks the same question of the same
 * field, and the answer has to be identical: hub days where the hub sent them,
 * the browser's count only for a hub from before `expires_in`.
 */
export function daysLeft(node: Node): number | null {
  return node.expires_in !== undefined ? node.expires_in : daysUntil(node.expires_at)
}

export function fleet(nodes: Node[]) {
  const online = nodes.filter((n) => n.online).length
  return { total: nodes.length, online, offline: nodes.length - online }
}

/**
 * Whether an agent has ever reported. A node created in the panel and not yet
 * installed is the only one that has not: no shape, no figures, and the sentence
 * that would explain it -- generate the install command and run it -- addressed
 * to the operator rather than to a visitor.
 *
 * Lives here rather than in the card because the list has to ask it before any
 * card is drawn; see [serving].
 */
export function deployed(node: Node): boolean {
  return node.cpu_cores > 0 || node.mem_total > 0
}

/**
 * What a visitor is shown. A machine whose agent never connected is left out
 * rather than drawn as an empty card: on a status page it says nothing about
 * anything, and a row of them reads as a fleet that is down. The panel lists
 * them all, which is also where they are installed from.
 *
 * The summary counts this list, so the tabs and the five tiles agree on how many
 * machines the page is about.
 */
export function serving(nodes: Node[]): Node[] {
  return nodes.filter(deployed)
}

/**
 * The busiest node rather than the fleet average: one machine pinned at 95% is
 * the thing to look at, and a row of idle ones would average it into nothing.
 */
export function busiest(nodes: Node[]): { node: Node; cpu: number } | null {
  let top: { node: Node; cpu: number } | null = null
  for (const node of nodes) {
    if (!node.online || !node.metrics) continue
    if (!top || node.metrics.cpu > top.cpu) top = { node, cpu: node.metrics.cpu }
  }
  return top
}

export type Flow = { rx: number; tx: number }

/** Today's counters, summed over every node -- offline machines keep them. */
export function today(nodes: Node[]): Flow {
  return nodes.reduce((sum, n) => ({ rx: sum.rx + n.day_rx, tx: sum.tx + n.day_tx }), { rx: 0, tx: 0 })
}

/** This instant's throughput. A node that is not reporting contributes nothing. */
export function live(nodes: Node[]): Flow {
  return nodes.reduce(
    (sum, n) => (n.online && n.metrics ? { rx: sum.rx + n.metrics.net_rx, tx: sum.tx + n.metrics.net_tx } : sum),
    { rx: 0, tx: 0 },
  )
}

export type Due = { soon: number; expired: number }

/**
 * Plans inside `within` days of ending. Expiry is counted apart from it, because
 * one is a bill to schedule and the other is a machine about to go dark.
 */
export function due(nodes: Node[], within = 30): Due {
  let soon = 0
  let expired = 0
  for (const node of nodes) {
    const days = daysLeft(node)
    if (days === null) continue
    if (days < 0) expired++
    else if (days <= within) soon++
  }
  return { soon, expired }
}

export type Residual = {
  /** What the running plans are still worth, in US dollars. */
  usd: number
  /** Nodes this figure is made of. */
  counted: number
  /** Nodes left out: no price, no expiry, a one-off purchase, or no rate. */
  left: number
}

/** The longest expiry an estimate believes: a century. */
const LONG_DAYS = 36_500

/**
 * What is left of the prepaid time, at `price x days left / days paid for`, in
 * the node's own currency: one daily rate per plan, times the days it still
 * covers. There is no monthly figure in the middle and no need for one -- the
 * rate comes out the same whether the cycle is billed by the month or by the
 * year, since a month of the denominator is 365/12 days either way (see
 * [cycleDays]). No hub field carries this, so it is an estimate and the card
 * says nothing more precise than a figure.
 *
 * A plan dated further out than one cycle was paid for further out -- years
 * bought up front -- so it is worth more than one cycle's price, and there is no
 * cap: capping there reported what the plan was bought for rather than what is
 * left of it, and made this figure disagree with the same machine's card. A node
 * already past its date is worth nothing rather than a negative amount. An
 * expiry past the century mark is a date nobody meant as a period, so it counts
 * as never ending instead of multiplying a plan into a figure out of the air.
 *
 * Null where there is nothing to prorate: no price, no expiry, or a one-off
 * purchase, which has no period. This is the arithmetic behind both the card on
 * the node page and the total on the overview, kept in one place so the two can
 * never answer differently about the same machine.
 */
export function planLeft(node: Node): number | null {
  if (!(node.price > 0)) return null
  const days = daysLeft(node)
  const paid = cycleDays(node.billing_cycle)
  if (days === null || paid === null) return null
  if (days > LONG_DAYS) return node.price
  return (node.price * Math.max(0, days)) / paid
}

/**
 * Every plan's [planLeft], converted to dollars and added up.
 *
 * Converted rather than summed by currency and shown as the largest group: that
 * answered "what is left in the currency most of my machines happen to be billed
 * in", which is not the question the card asks. A currency the rate table does
 * not know is left out and counted rather than converted at a guess, and so is a
 * one-off purchase.
 */
export function residual(nodes: Node[]): Residual | null {
  let usd = 0
  let counted = 0
  let left = 0
  for (const node of nodes) {
    const worth = planLeft(node)
    const converted = worth === null ? null : toUSD(worth, node.currency)
    if (converted === null) {
      left++
      continue
    }
    usd += converted
    counted++
  }
  if (!counted) return null
  // Rounded once, at the end: the tail of a converted sum is float noise, and
  // what is drawn is a whole dollar anyway.
  return { usd: Math.round(usd * 100) / 100, counted, left }
}

export type Monthly = {
  /** What the running plans cost each month, in US dollars. */
  usd: number
  /** Nodes this figure is made of. */
  counted: number
  /** Nodes left out: no price, a one-off purchase, or no rate. */
  left: number
}

/**
 * What the fleet costs a month: one month's price per plan, added up. The other
 * end of [residual] -- that one says what is left of the prepaid time, this one
 * what the time is bought at -- and the card reads the pair as "worth this,
 * costs that".
 *
 * A plan is divided by the months it was bought for, so an annual plan at 365 is
 * 30.42 a month and a triennial at 90 is 2.50. Divided by months and not by
 * [cycleDays] over thirty: the two are the same rate (a cycle's days are its
 * months by `365/12`), so a monthly figure can never disagree with the residual
 * it sits beside.
 *
 * An expiry date is not needed here. A plan with a price and a cycle costs its
 * month whether or not anyone has typed the day it lapses, which is the one way
 * this figure is made of more machines than [residual] is. Nothing else differs:
 * a one-off purchase has no month, a currency the table cannot place is left out
 * and counted rather than converted at a guess, and the sum is converted and
 * rounded once at the end.
 */
export function monthly(nodes: Node[]): Monthly | null {
  let usd = 0
  let counted = 0
  let left = 0
  for (const node of nodes) {
    const months = node.price > 0 ? cycleMonths(node.billing_cycle) : null
    const converted = months === null ? null : toUSD(node.price / months, node.currency)
    if (converted === null) {
      left++
      continue
    }
    usd += converted
    counted++
  }
  if (!counted) return null
  return { usd: Math.round(usd * 100) / 100, counted, left }
}
