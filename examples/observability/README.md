# Local observability stack

Starts an OpenTelemetry Collector and Jaeger. Traces are forwarded to Jaeger;
metrics and logs are printed by the Collector's debug exporter.

```bash
cd examples/observability
docker compose up -d
```

Then run the CLI with the `observability` feature:

```bash
cargo run -p tower-agent-cli --features observability -- \
  --observability \
  --otel-endpoint http://localhost:4318 \
  --otel-sampling 1.0 \
  --log-format json \
  --log-file /tmp/tower-agent.log \
  "explain this repository"
```

Open <http://localhost:16686> and select the `tower-agent` service.

To export logs over OTLP as well, add the `otlp-logs` feature and set
`--log-otlp` (the CLI flag is available in builds with that feature):

```bash
cargo run -p tower-agent-cli --features observability,observability-logs -- ...
```
