---
name: odoo-month-end-close
description: Walk through closing the monthly books in Odoo, checking unposted entries and reconciliation before locking the period.
metadata:
  triggers: "close the books, month-end close, tutup buku, laporan bulanan"
  requires: "odoo:account.move.read"
  runs: "chat"
---
# Month-end close in Odoo

Example starter skill. Adjust the steps to your own closing procedure.

1. List journal entries in the closing month that are still in draft. Ask the user whether to post or remove each one; do not post them yourself.
2. Check the bank journals: every statement line in the month should be reconciled. List the ones that are not.
3. Compare the receivable and payable totals with last month and point out any change above 20%.
4. Read `references/checklist.md` and go through each item with the user.
5. Only when the user confirms every item, tell them to set the lock date in Accounting settings. Do not set it yourself.

Report what you found as a short list: done, needs attention, not checked.
