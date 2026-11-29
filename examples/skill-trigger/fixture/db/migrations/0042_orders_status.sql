-- Add order status tracking and speed up the admin dashboard query
ALTER TABLE orders ADD COLUMN status text NOT NULL DEFAULT 'pending';
CREATE INDEX idx_orders_user_status ON orders (user_id, status);
ALTER TABLE orders ALTER COLUMN total_cents TYPE bigint;
