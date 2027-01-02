# Sidebar billing summary

Choose **Organization → Billing** in the primary navigation. The desktop sidebar opens by default from 1024px wide at any height.
In narrower windows or when the sidebar is closed, choose **Show sidebar** first.

Owners with billing enabled see the remaining amount next to **Billing**.
Focus or hover over the row to see the funding source and any warnings. Select the row to open Billing.

The [billing summary rules](../../README.md#sidebar-billing-summary) describe how the console selects a funding source.

## Mock preview checks

Use the local mock console with the following paths. The previews use synthetic balances and leave production requests unchanged.

| Path | Expected result |
| --- | --- |
| `/dashboard/boxes?preview=balance-subscription` | The tooltip shows 25% used and $187.50 left on a $250 plan. |
| `/dashboard/boxes?preview=balance-wallet` | The tooltip shows the wallet balance when the organization has no subscription. |
| `/dashboard/boxes?preview=new-user` | An unfunded account shows $0.00 and a “No balance remaining” warning. |

The new-user fixture also clears CI runner inventory and used capacity through navigation.
The opt-in Quickstart handoff demo creates a complete Box fixture.

## Historical screenshots

These mock screenshots record the original sidebar implementation.

[Before](before.png) · [Subscription](subscription.png) · [Wallet](wallet.png) · [New user](new-user.png)
