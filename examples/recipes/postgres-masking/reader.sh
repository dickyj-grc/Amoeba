#!/bin/sh
# Runs once, when PostgreSQL first starts: the account the database service
# uses. It can read the two demo tables and nothing else.
set -eu
psql -v ON_ERROR_STOP=1 -U postgres -v password="$READER_PASSWORD" <<'SQL'
CREATE ROLE finance_reader LOGIN PASSWORD :'password';
GRANT SELECT ON customers, loans TO finance_reader;
SQL
