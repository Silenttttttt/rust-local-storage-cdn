# syntax=docker/dockerfile:1
# Multi-stage Rust build for maximum performance
# Pinned stable toolchain (was rustlang/rust:nightly-slim: a moving nightly's never-type fallback
# change, Rust issue #148922, broke redis 0.24 / sqlx 0.7 and so every rebuild). Bump deliberately.
FROM rust:1.97.1-slim-bookworm@sha256:2775a09d208ff0d7c1f50490c45b62db929e87ba1dcbc3f2132ac71a704bcdd3 AS builder

# Install system dependencies for building
RUN apt-get update && apt-get install -y \
    pkg-config \
    libssl-dev \
    && rm -rf /var/lib/apt/lists/*

# Create app directory
WORKDIR /app

# Copy Cargo files first for better layer caching
COPY Cargo.toml Cargo.lock ./

# Set SQLx to offline mode to avoid database connection during build
ENV SQLX_OFFLINE=true

# Copy SQLx offline data files (essential for offline builds)
COPY .sqlx ./.sqlx

# Create dummy main.rs to build dependencies
RUN mkdir src && echo "fn main() {}" > src/main.rs

# Build dependencies (this layer will be cached)
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/app/target \
    cargo build --release && rm -rf src

# Copy source code and migrations
COPY src ./src
COPY migrations ./migrations

# Build the actual application (binary copied out; cache mount is not persisted in image)
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/app/target \
    cargo build --release && cp /app/target/release/local-storage /tmp/local-storage

# Runtime stage with Debian slim (compatible with glibc)
FROM debian:bookworm-slim

# Install runtime dependencies and ca-certificates
RUN apt-get update && apt-get install -y \
    ca-certificates \
    libssl3 \
    wget \
    && rm -rf /var/lib/apt/lists/*

# Create non-root user
RUN groupadd -g 1001 appgroup && \
    useradd -u 1001 -g appgroup -m appuser

# Create storage directory
RUN mkdir -p /storage && \
    chown appuser:appgroup /storage

# Copy binary and migrations from builder stage
COPY --from=builder /tmp/local-storage /usr/local/bin/local-storage
COPY --from=builder /app/migrations /app/migrations
RUN chmod +x /usr/local/bin/local-storage && chown -R appuser:appgroup /app

# Switch to non-root user
USER appuser

# Expose port
EXPOSE 8080

# Health check
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --retries=3 \
    CMD wget --no-verbose --tries=1 --spider http://localhost:8080/health || exit 1

# Run the application
CMD ["/usr/local/bin/local-storage"] 