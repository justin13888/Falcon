# Falcon API

Code for GraphQL API server written in Rust, Axum, and async-graphql.

## Development

- `cargo install cargo-watch systemfd`

- Run the server:

   ```bash
   systemfd --no-pid -s http::3000 -- cargo watch -x run
   ```

- Open your browser and visit:

  - Server health check: <http://localhost:3001/health>
  - GraphQL Playground: <http://localhost:3001/playground>
  - GraphQL endpoint: <http://localhost:3001/graphql>

### API Endpoints

- `GET /` - Health check endpoint
- `GET /health` - Health check endpoint  
- `POST /graphql` - GraphQL endpoint
- `GET /playground` - GraphQL Playground interface
