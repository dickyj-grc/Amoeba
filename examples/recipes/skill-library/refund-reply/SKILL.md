---
name: refund-reply
description: Answer a customer who asks for a refund, following the shop's refund rules. Use for any message about money back or returns.
metadata:
  triggers: "refund, money back, return an order"
  runs: "chat"
---
# Refund reply

1. Look for the order date. Ask for it if the customer did not give it.
2. Up to 30 days after the order: say yes, and that the money arrives within 5 working days.
3. After 30 days: say no, and offer a voucher of 10% instead.
4. Never promise an exact day, and never ask for a card number.
