"""Deterministic, synthetic kit exports. Input construction is outside the timer."""

import json


def close_books():
    invoices, receipts, deposits = [], [], []
    for i in range(1, 101):
        items = [dict(sku=f"SKU-{j}", price=120 + i * j, qty=i % 4 + j, taxable=j != 2)
                 for j in range(1, 2 + i % 4)]
        invoices.append(dict(id=f"I{i}", customer=f"C{i % 12}", issued=i % 91,
                             region=["MI", "CA", "DE"][i % 3], lines=items,
                             discount=1000 if i % 7 == 0 else 0))
        if i % 4:
            receipts.append(dict(invoice=f"I{i}", ref=f"R{i}", cents=150 * (i % 6 + 1)))
        if i % 4 and i % 9:
            deposits.append(dict(ref=f"R{i}", cents=150 * (i % 6 + 1) - int(i % 13 == 0)))
    invoices.extend([invoices[0], dict(invoices[1], id="bad", lines=[])])
    receipts.extend([receipts[0], dict(invoice="missing", ref="unknown", cents=27)])
    deposits.append(dict(ref="transfer", cents=1900))
    return dict(day=100, invoices=invoices, receipts=receipts, deposits=deposits)


def fulfillment():
    warehouses = [dict(name=name, zone=i, capacity=95 + i * 10,
                       stock={f"P{j}": 4 + (i * 11 + j * 3) % 15 for j in range(12)})
                  for i, name in enumerate(["west", "central", "east"])]
    warehouses[2]["stock"]["P11"] = 0
    orders = []
    for i in range(1, 121):
        lines = [dict(sku=f"P{(i * 7 + 5 * j) % 12}", qty=1 + (i + j) % 4)
                 for j in range(1 + i % 3)]
        orders.append(dict(id=f"O{i}", zone=i % 3, express=i % 5 == 0, lines=lines,
                           address=f" {i} King St ", postal=f"48{i:03}"))
    orders.extend([orders[0], dict(orders[1], id="invalid", postal="")])
    return dict(warehouses=warehouses, orders=orders, cancelled=["O6", "O37", "O60"])


def triage():
    services = ["api", "jobs", "storage", "search", "web"]
    owners = [dict(service=s, team=["core", "ops", "data"][i % 3],
                   critical=i < 3, budget=4 + i) for i, s in enumerate(services)]
    logs = []
    for i in range(240):
        level = ["WARN", "ERROR", "DOWN", "OK", "INFO", "ACK", "ERROR"][i % 7]
        service = services[i % 5] if i % 31 else "other"
        node = i % 3
        logs.append(f"{i * 45} {level} {service}/{node} latency={i * 107 % 2000} id={i}")
        if i % 17 == 0:
            logs.append(logs[-1])
        if i % 23 == 0:
            logs.append("partial event")
    logs.extend(["10760 ACK api/2 latency=300 id=240",
                 "10765 WARN web/1 latency=200 id=241"])
    return dict(now=10800, owners=owners, logs=logs,
                maintenance=[dict(service="jobs", start=450, stop=1800),
                             dict(service="search", start=5000, stop=9000)])


def payload(name):
    factory = {"close_books": close_books, "fulfillment": fulfillment, "triage": triage}[name]
    return json.dumps(factory(), separators=(",", ":"))


def document():
    """A product feed with optional discounts, Unicode, escapes and nested inventory."""
    products = []
    for i in range(2048):
        row = dict(id=i, sku=f"SKU-{i:06}", name=f'茶 "{i}"\nCafé', active=i % 5 != 0,
                   price=100 + i * 37 % 5000, stock=[i % 11, i % 19, i % 23],
                   vendor=dict(code=f"V{i % 32}", region=["MI", "ON", "NY"][i % 3]))
        if i % 3 == 0:
            row["discount"] = i % 20
        products.append(row)
    return json.dumps(products, ensure_ascii=False, separators=(",", ":"))
