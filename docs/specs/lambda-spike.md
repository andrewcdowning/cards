# Lambda spike: the data plane behind API Gateway

Status: spike, built and tested in `crates/chuck-lambda`. It uses the in-memory backend, so it is a proof of the host, not a
deployable service. Nothing in the shared crates changed for it.

## The question

Can the router that serves the local server run as a Lambda function behind API Gateway, and what does it need that the local
server does not?

## The answer

Yes, unchanged. `chuck_http::api::router_for(state, &[Plane::Data])` is served by `lambda_http` as it is. The crate adds two
things of its own:

- **Identity from the gateway.** API Gateway authenticates the caller (JWT authorizer, Lambda authorizer or Cognito) and puts
  the result in the request context, not in a header. `identity_layer` copies the account id (`sub`, or `principalId`) and the
  display name into a header that `GatewayIdentity` reads, and first removes any copy the client sent, so a client cannot choose
  its identity. The shared `Authenticator` trait did not need to change.
- **The stage name.** An HTTP API with a named stage (not `$default`) passes paths that start with the stage; the router is also
  served under that prefix when `CHUCK_STAGE` is set. A REST API passes paths without the stage, and
  `AWS_LAMBDA_HTTP_IGNORE_STAGE_IN_PATH=true` stops the runtime adding it back (it is set in `main`). Both cases are tested.

## What was checked

`crates/chuck-lambda/tests/gateway.rs` feeds real API Gateway events (HTTP API v2 and REST API v1, as JSON) through the same
adapter the Lambda runtime uses, into the same router, and reads the reply as the JSON API Gateway would get. 11 tests:
write and read through a JWT authorizer; query strings and cursors in both event formats; one person never sees another's cards;
requests without an authorizer are refused; a forged identity header is ignored; Lambda-authorizer and REST styles name the same
account; named stages; only the planes the function serves answer; files go in and out as base64 (a JPEG comes back byte for
byte); the page and `/healthz` need no sign-in.

Speed, in this process and without the network: a write through the whole gateway path takes about 0.25 ms and a page of 50
cards about 0.46 ms (release build, in-memory store). The release binary is 5.5 MB, against 9.6 MB for the local server, which
also carries SQLite. These are not Lambda numbers: no cold start, no network, and the target is Linux, not this machine.

## What does not fit Lambda yet

Each of these is a finding, not a fix. Nothing was changed for them.

| Finding | Why it matters | Likely change |
| --- | --- | --- |
| **Uploads over 6 MB.** The upload limit is 25 MB (`MAX_UPLOAD_BYTES`) and images up to 20 MB. A Lambda request body is limited to 6 MB (API Gateway: 10 MB), and the gateway sends it base64 encoded, which adds a third. | Larger pictures and recordings would fail only on Lambda. | Pre-signed S3 uploads: the API returns a URL, the client sends the file to S3, then tells the API to attach it. Needs a new endpoint pair and a `BlobStore` that can mint URLs. |
| **Downloads and exports.** A Lambda response is limited to 6 MB. Files are streamed from memory today, and the account export builds the whole ZIP in memory (cap 1 GB). | Large files and any real account export fail. | Redirect to a short-lived S3 URL for files; build the export into S3 and return its URL. This is the "streaming export" item. |
| **Background loops.** The file sweeper and the reminder sender are loops inside the server process. | Lambda has no process to keep a loop in. | Run each tick as a scheduled invocation (EventBridge). `AdminService::sweep_unattended` and `ReminderDispatcher::tick` are already one call each; they need a thin entry point, not a rewrite. |
| **The reminder sender must run exactly once.** | Two concurrent invocations could send the same reminder. | The claim in `NotifyRecords::advance_reminder` already stops two handlers moving one reminder on, but delivery happens before the claim today. A cloud deployment should claim first, or run the sender with reserved concurrency of 1. |
| **State.** The memory store lives and dies with one execution environment, and different environments do not share it. | Spike only. | A cloud store crate (DynamoDB or Aurora) and an S3 `BlobStore`. |
| **The store traits were synchronous.** The handlers ran them on blocking threads, which works in Lambda (the tests did exactly this). | A cloud database client is async; blocking a thread to wait on it wastes the function's time and memory. | **Done** by the async conversion (`docs/specs/async-conversion.md`): every storage trait is async, so a cloud store is a plain implementation. |
| **Authentication choices.** The self-hosted providers (shared token, trusted header, JWT) are not used here; the gateway authenticates. | A deployment must pick the gateway's authorizer. | Nothing in code. Document it with the deployment. |

## What stays the same for the local server

The shared crates were not touched; `chuck-lambda` is a new leaf that nothing depends on. `tests/workspace.rs` lists it with
the crates it may use (core, data, control, http and, for the spike only, testkit) and forbids SQLite there. The full suite,
including the conformance cases on both backends and the browser tests, passes unchanged.

## Not done

No deployment, no infrastructure template, no cold-start measurement, no Linux/arm64 build, no real API Gateway. Those need an
AWS account and are the next step after the async conversion and a real cloud store.
