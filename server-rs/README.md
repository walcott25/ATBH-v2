# ATBH Backend (Rust)

Drop-in Rust replacement for the Node/Express backend in `server/index.ts` and the Vercel serverless handlers in `api/`. Built with Axum + SQLx + Tokio for speed and reliability.

## Endpoints

- `GET /api/health`
- `POST /api/nvidia/chat` (Groq proxy)
- `POST /api/paystack/verify`
- `POST /api/paystack/webhook`
- `POST /api/donations/record`
- `GET /api/donations/history?email=...`
- `GET /api/donations/stats`
- `GET /api/admin/analytics`
- `POST /api/bookings`
- `GET /api/weather`
- `POST|DELETE|GET /api/push-subscribe`

## Run

```bash
cd server-rs
cp .env.example .env   # fill in values
cargo run --release
```

The server listens on `PORT` (default `3001`), matching the existing frontend/proxy expectations.

## Notes

- Uses Postgres via `DATABASE_URL` (or `POSTGRES_URL`), same as the Vercel/Neon deployment path.
- The schema is created automatically on startup (`donations` table).
- Paystack webhook signature is verified with HMAC-SHA512 (constant-time compare).
- Push-subscribe stores subscriptions in memory (like the current serverless handler). Encrypted web-push delivery requires adding VAPID+payload encryption.
- For Vercel deployment you can run this as a standalone service (Fly/Render/Railway/etc.) or keep Vercel functions; the API contract is compatible.
