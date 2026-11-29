"""Load customers into the CRM staging table."""
import csv, datetime, sqlite3, sys

path = sys.argv[1] if len(sys.argv) > 1 else "data/customers.csv"
db = sqlite3.connect("crm.db")
db.execute("CREATE TABLE IF NOT EXISTS customers (id INTEGER PRIMARY KEY, name TEXT, email TEXT, phone TEXT, balance REAL, signup DATE)")
with open(path, newline="") as f:
    for row in csv.DictReader(f):
        db.execute(
            "INSERT OR REPLACE INTO customers VALUES (?, ?, ?, ?, ?, ?)",
            (int(row["id"]), row["name"], row["email"], row["phone"],
             float(row["balance"]),
             datetime.date.fromisoformat(row["signup_date"])),
        )
db.commit()
