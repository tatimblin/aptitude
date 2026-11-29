CREATE TABLE orders (
  id bigserial PRIMARY KEY,
  user_id bigint NOT NULL REFERENCES users(id),
  total_cents integer NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now()
);
