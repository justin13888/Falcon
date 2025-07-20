use async_graphql::{EmptyMutation, EmptySubscription, Object, Schema, SimpleObject};
use async_graphql_axum::{GraphQLRequest, GraphQLResponse};
use axum::{
    Router,
    extract::State,
    http::StatusCode,
    response::{Html, IntoResponse},
    routing::{get, post},
};
use tower_http::cors::CorsLayer;

// Define a simple GraphQL object
#[derive(SimpleObject)]
struct User {
    id: i32,
    name: String,
    email: String,
}

// Define the Query root
struct Query;

#[Object]
impl Query {
    async fn hello(&self) -> &str {
        "Hello, GraphQL world!"
    }

    async fn users(&self) -> Vec<User> {
        vec![
            User {
                id: 1,
                name: "Alice".to_string(),
                email: "alice@example.com".to_string(),
            },
            User {
                id: 2,
                name: "Bob".to_string(),
                email: "bob@example.com".to_string(),
            },
        ]
    }

    async fn user(&self, id: i32) -> Option<User> {
        if id == 1 {
            Some(User {
                id: 1,
                name: "Alice".to_string(),
                email: "alice@example.com".to_string(),
            })
        } else if id == 2 {
            Some(User {
                id: 2,
                name: "Bob".to_string(),
                email: "bob@example.com".to_string(),
            })
        } else {
            None
        }
    }
}

// GraphQL schema type
type FalconSchema = Schema<Query, EmptyMutation, EmptySubscription>;

// GraphQL handler
async fn graphql_handler(
    State(schema): State<FalconSchema>,
    req: GraphQLRequest,
) -> GraphQLResponse {
    schema.execute(req.into_inner()).await.into()
}

// GraphQL Playground handler
async fn graphql_playground() -> impl IntoResponse {
    Html(async_graphql::http::playground_source(
        async_graphql::http::GraphQLPlaygroundConfig::new("/graphql"),
    ))
}

// Health check endpoint
async fn health_check() -> impl IntoResponse {
    (StatusCode::OK, "Falcon GraphQL Server is running!")
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Create GraphQL schema
    let schema = Schema::build(Query, EmptyMutation, EmptySubscription).finish();

    // Build the Axum app
    let app = Router::new()
        .route("/", get(health_check))
        .route("/health", get(health_check))
        .route("/graphql", post(graphql_handler))
        .route("/playground", get(graphql_playground))
        .with_state(schema)
        .layer(CorsLayer::permissive());

    // Start the server
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3001").await?;
    println!("🚀 Falcon GraphQL Server running at http://localhost:3001");
    println!("📊 GraphQL Playground available at http://localhost:3001/playground");

    axum::serve(listener, app).await?;

    Ok(())
}
