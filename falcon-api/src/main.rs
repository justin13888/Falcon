use async_graphql::{EmptyMutation, EmptySubscription, Object, Schema, SimpleObject};
use async_graphql_axum::{GraphQLRequest, GraphQLResponse};
use axum::{
    Router,
    extract::State,
    http::StatusCode,
    response::{Html, IntoResponse},
    routing::{get, post},
};
use eyre::Result;
use listenfd::ListenFd;
use tokio::net::TcpListener;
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
async fn main() -> Result<()> {
    color_eyre::install()?;
    // Initialize tracing subscriber with envfilter
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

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
    let mut listenfd = ListenFd::from_env();
    let listener = match listenfd.take_tcp_listener(0).unwrap() {
        // if we are given a tcp listener on listen fd 0, we use that one
        Some(listener) => {
            listener.set_nonblocking(true).unwrap();
            TcpListener::from_std(listener).unwrap()
        }
        // otherwise fall back to local listening
        None => TcpListener::bind("127.0.0.1:3000").await.unwrap(),
    };

    let addr = listener.local_addr()?;
    println!("🚀 Falcon GraphQL Server running at http://{addr}");
    println!("📊 GraphQL Playground available at http://{addr}/playground");

    axum::serve(listener, app).await?;

    Ok(())
}
