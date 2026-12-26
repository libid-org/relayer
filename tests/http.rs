//! The HTTP API on anvil, served in-process on a random port: quote, relay, status,
//! refusals by name, debts and their repayment, per-IP limits, health, metrics and the
//! ledger's stats. Needs `anvil` on `PATH`.

#![allow(dead_code, unused_imports)]

include!("common/onboarding.rs");

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        Mutex,
    },
    time::Duration,
};

use relayer::{
    http::{
        serve,
        Limits,
        Service,
    },
    stats::stats,
};
use serde_json::{
    json,
    Value,
};

/// A server on random ports, and every body it answered.
struct Server {
    url: String,
    metrics: String,
    service: Arc<Service<DynProvider>>,
    seen: Mutex<String>,
}

impl Server {
    /// `o`'s relayer under `config`, ticking every `every`.
    async fn start(o: &Onboarding, config: Config, db: &Path, every: Duration) -> Self {
        let limits = Limits {
            timeout: Duration::from_secs(30),
            concurrency: 8,
        };
        Self::within(o, config, db, every, limits).await
    }

    /// [`Self::start`], its API within `limits`.
    async fn within(
        o: &Onboarding,
        config: Config,
        db: &Path,
        every: Duration,
        limits: Limits,
    ) -> Self {
        let relayer = Relayer::start(o.relayer.clone(), config, db).await.unwrap();
        let service = Service::new(relayer, Duration::from_secs(5));
        let bind = || tokio::net::TcpListener::bind("127.0.0.1:0");
        let (api, metrics) = (bind().await.unwrap(), bind().await.unwrap());
        let at =
            |l: &tokio::net::TcpListener| format!("http://{}", l.local_addr().unwrap());
        let (url, metrics_url) = (at(&api), at(&metrics));
        let listeners = (api, metrics);
        let serving = serve(
            service.clone(),
            every,
            limits,
            listeners,
            std::future::pending(),
        );
        tokio::spawn(serving);
        let seen = Mutex::default();
        Self {
            url,
            metrics: metrics_url,
            service,
            seen,
        }
    }

    /// `path`'s status and body, JSON or text: a POST of `body` when given, else a GET;
    /// `/metrics` on its own listener.
    async fn call(&self, path: &str, body: Option<Value>) -> (u16, Value) {
        self.call_from(path, body, None).await
    }

    /// [`Self::call`] from the client `ip`, named in `X-Forwarded-For` when given.
    async fn call_from(
        &self,
        path: &str,
        body: Option<Value>,
        ip: Option<&str>,
    ) -> (u16, Value) {
        let base = if path == "/metrics" {
            &self.metrics
        } else {
            &self.url
        };
        let (http, url) = (reqwest::Client::new(), format!("{base}{path}"));
        let request = match body {
            Some(body) => http.post(url).json(&body),
            None => http.get(url),
        };
        let request = match ip {
            Some(ip) => request.header("x-forwarded-for", format!("9.9.9.9, {ip}")),
            None => request,
        };
        let response = request.send().await.unwrap();
        let headers = response.headers();
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(headers["x-content-type-options"], "nosniff");
        let status = response.status().as_u16();
        let text = response.text().await.unwrap();
        self.seen.lock().unwrap().push_str(&text);
        let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
        (status, body)
    }

    /// `request` relayed: the status and body answered.
    async fn relay(&self, request: &Request) -> (u16, Value) {
        self.relay_from(request, None).await
    }

    /// `request` relayed from the client `ip`.
    async fn relay_from(&self, request: &Request, ip: Option<&str>) -> (u16, Value) {
        self.call_from("/v1/relay", Some(wire(request)), ip).await
    }

    /// Mines `receipt_lag_blocks` and ticks: charged rows are dropped.
    async fn past_lag(&self, o: &Onboarding) {
        let lag = o.config().receipt_lag_blocks;
        o.owner.anvil_mine(Some(lag), None).await.unwrap();
        self.service.tick().await;
    }

    /// Ticks and mines until request `id` is `status`.
    async fn settle(&self, o: &Onboarding, id: &Value, status: &str) -> Value {
        let path = format!("/v1/relay/{}", id.as_str().unwrap());
        for _ in 0..50 {
            self.service.tick().await;
            o.owner.evm_mine(None).await.unwrap();
            let (_, body) = self.call(&path, None).await;
            if body["status"] == status {
                return body;
            }
        }
        panic!("unsettled: {}", self.call(&path, None).await.1)
    }

    /// The onboarding relayed, then `planted` code at the wallet before its send is
    /// mined: it lands with no refund. Its loss: gas, plus the value fronted unless
    /// it reverted.
    async fn unrefunded(&self, o: &Onboarding, planted: &str) -> U256 {
        self.unrefunded_from(o, planted, None).await
    }

    /// [`Self::unrefunded`] from the client `ip`.
    async fn unrefunded_from(
        &self,
        o: &Onboarding,
        planted: &str,
        ip: Option<&str>,
    ) -> U256 {
        let request = o.request_for(&o.onboarding()).await;
        let (code, accepted) = self.relay_from(&request, ip).await;
        assert_eq!(code, 202, "{accepted}");
        o.owner.anvil_set_auto_mine(false).await.unwrap();
        self.service.tick().await;
        o.set_code(o.wallet, planted).await;
        o.owner.anvil_set_auto_mine(true).await.unwrap();
        let done = self.settle(o, &accepted["id"], "included").await;
        let value = if done["reverted"] == true {
            U256::ZERO
        } else {
            o.value
        };
        cost(o, &done).await + value
    }

    /// The value of the gauge `name` at a scrape.
    async fn gauge(&self, name: &str) -> f64 {
        let (_, metrics) = self.call("/metrics", None).await;
        let (metrics, name) =
            (metrics.as_str().unwrap(), format!("libid_relayer_{name} "));
        let line = metrics.lines().find(|l| l.starts_with(&name)).unwrap();
        line.rsplit(' ').next().unwrap().parse().unwrap()
    }
}

/// `body`'s wei amount `field`.
fn wei(body: &Value, field: &str) -> U256 {
    body[field].as_str().unwrap().parse().unwrap()
}

/// `request` as JSON; a quote ignores its `gasLimit`.
fn wire(request: &Request) -> Value {
    let create = request.create.map(
        |c| json!({"platformId": c.platform_id, "idNode": c.id_node, "salt": c.salt}),
    );
    json!({"wallet": request.wallet, "create": create, "data": request.data,
           "gasLimit": request.gas_limit})
}

/// The cost of the receipt of a status body's send: gas at its price.
async fn cost(o: &Onboarding, status: &Value) -> U256 {
    let hash: B256 = status["txHashes"][0].as_str().unwrap().parse().unwrap();
    let receipt = o
        .owner
        .get_transaction_receipt(hash)
        .await
        .unwrap()
        .unwrap();
    gas_cost(&receipt)
}

fn name(body: &Value) -> &str {
    body["error"]["name"].as_str().unwrap_or_default()
}

/// Quoted, relayed and included over HTTP, signed and priced as its quote's answer
/// says; health, metrics and stats then count it.
#[tokio::test]
async fn an_onboarding_relayed_over_http_lands_and_is_counted() {
    let (o, path) = (Onboarding::new(true).await, db("http"));
    let s = Server::start(&o, o.config(), &path, Duration::from_millis(100)).await;
    let batch = |refund| Batch(o.batch(o.repay(refund)), o.value, vec![&o.k], None);
    let draft = o.request(o.authorize(&batch(o.refund()), None).await);
    let (code, quote) = s.call("/v1/quote", Some(wire(&draft))).await;
    assert_eq!(code, 200, "{quote}");
    assert_eq!(quote["relayer"], json!(o.relayer_address));
    assert_eq!(
        (&quote["surcharge"], &quote["debt"]),
        (&json!("0"), &json!("0"))
    );
    let floors: Vec<u64> = serde_json::from_value(quote["callGas"].clone()).unwrap();
    let gas_limit = quote["gasLimit"].as_u64().unwrap();
    let price = wei(&quote, "minRefund");
    assert!(price > U256::ZERO && wei(&quote, "maxFeePerGas") > U256::ZERO);
    assert_eq!(wei(&quote, "l1FeeBound"), U256::ZERO);
    assert!(quote["validUntil"].as_u64().unwrap() > o.now().await);
    let refund = o.value + price + wei(&quote, "surcharge") + wei(&quote, "debt");
    let signed = o.authorize(&batch(refund), Some(&floors)).await;
    let request = o.request_at(&signed, gas_limit).await;
    let mut low = wire(&request);
    low["gasLimit"] = 50_000.into();
    let (code, low) = s.call("/v1/relay", Some(low)).await;
    assert_eq!((code, name(&low)), (400, "GasLimitTooLow"), "{low}");
    assert!(low["error"]["args"]["required"].as_u64().unwrap() > 50_000);
    // No X-Forwarded-For: per-IP limits are off.
    let (code, accepted) = s.relay(&request).await;
    assert_eq!((code, &accepted["status"]), (202, &json!("queued")));
    let done = s.settle(&o, &accepted["id"], "included").await;
    assert_eq!(done["reverted"], false, "{done}");
    let (code, again) = s.relay(&request).await;
    assert_eq!(
        (code, again),
        (202, json!({"id": accepted["id"], "status": "included"}))
    );
    o.assert_onboarded(refund).await;

    let stats = stats(&path).unwrap();
    let (spent, repaid) = (cost(&o, &done).await, refund - o.value);
    let shown = format!(
        "requests      included 1\n\
         pending       0\n\
         debt          0 wei\n\
         spent         {spent} wei\n\
         repaid        {repaid} wei\n"
    );
    assert_eq!(stats.to_string(), shown);
    let (spent, repaid) = (spent.to_string(), repaid.to_string());
    let json = json!({"requests": {"included": 1}, "pending": 0, "debt": "0",
                      "spent": spent, "repaid": repaid});
    assert_eq!(stats.json(), json);

    let noncanonical = json!({"wallet": o.wallet, "data": "0x00", "gasLimit": GAS_LIMIT});
    let (code, refused) = s.call("/v1/relay", Some(noncanonical)).await;
    assert_eq!((code, name(&refused)), (400, "NoncanonicalData"));
    assert_eq!(s.call("/health", None).await, (200, json!("OK")));
    let (_, metrics) = s.call("/metrics", None).await;
    let refusals = "libid_relayer_refusals_total{reason=\"NoncanonicalData\"} 1";
    assert!(metrics.as_str().unwrap().contains(refusals), "{metrics}");
    assert_eq!(s.gauge("paused").await, 0.0);
    assert_eq!(s.gauge("oldest_in_flight_seconds").await, 0.0);
    assert!(s.gauge("since_last_tick_seconds").await < 5.0);
    assert!(s.gauge("key_balance_wei").await > 0.0);
    assert_eq!(s.gauge("debt_wei").await, 0.0);
    assert_eq!(s.call("/nowhere", None).await.0, 404);
    let main_port = reqwest::get(format!("{}/metrics", s.url)).await.unwrap();
    assert_eq!(main_port.status(), 404, "/metrics on the API's port");
}

/// Over HTTP a batch that queues a root operation is quoted with its second step's gas,
/// and its status has that step beside its own; both are null or 0 for another batch.
#[tokio::test]
async fn a_second_step_is_quoted_and_reported_over_http() {
    let (o, path) = (Onboarding::new(true).await, db("http-root"));
    o.land(&o.sign(&o.onboarding()).await, o.value).await;
    o.owner.evm_mine(None).await.unwrap();
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let s = Server::start(&o, o.config(), &path, Duration::from_secs(3600)).await;
    let (_, config) = s.call("/v1/config", None).await;
    assert_eq!(config["maxRootDelaySeconds"], 10);
    let delay = IWebWallet::setRootDelayCall::new((5,)).abi_encode();
    let queue = IWebWallet::queueRootCall::new((delay.into(),)).abi_encode();
    let queue = call(o.wallet, U256::ZERO, queue);
    let refund = o.repay(U256::from(CLAIMED / 100));
    let relayed = async |calls: Vec<Execution>, root_gas: u64| {
        let b = Batch(calls, U256::ZERO, vec![&o.k], None);
        let draft = o.request_at(&o.authorize(&b, None).await, 0).await;
        let (code, q) = s.call("/v1/quote", Some(wire(&draft))).await;
        assert_eq!((code, &q["rootGasLimit"]), (200, &json!(root_gas)), "{q}");
        let gas_limit = q["gasLimit"].as_u64().unwrap();
        let price = U256::from(gas_limit + root_gas) * wei(&q, "maxFeePerGas");
        assert_eq!(wei(&q, "minRefund"), price + wei(&q, "l1FeeBound"));
        let floors: Vec<u64> = serde_json::from_value(q["callGas"].clone()).unwrap();
        let data = o.authorize(&b, Some(&floors)).await;
        let (code, accepted) = s.relay(&o.request_at(&data, gas_limit).await).await;
        assert_eq!(code, 202, "{accepted}");
        accepted["id"].clone()
    };
    let id = relayed(vec![queue, refund.clone()], 150_000).await;
    let status = async || {
        let id = id.as_str().unwrap();
        s.call(&format!("/v1/relay/{id}"), None).await.1
    };
    assert_eq!(status().await["root"], json!({"status": "waiting"}));
    s.settle(&o, &id, "included").await;
    for _ in 0..3 {
        s.service.tick().await;
        o.owner.evm_mine(None).await.unwrap();
    }
    let done = status().await;
    let root = &done["root"];
    let block = done["blockNumber"].as_u64().unwrap();
    assert!(root["blockNumber"].as_u64().unwrap() > block, "{done}");
    assert_eq!(
        (&root["status"], &root["reverted"]),
        (&json!("included"), &json!(false))
    );
    assert_eq!(root["txHashes"].as_array().unwrap().len(), 1, "{done}");
    assert_ne!(root["txHashes"], done["txHashes"], "{done}");

    s.past_lag(&o).await;
    let id = relayed(vec![refund.clone(), refund], 0).await;
    let done = s.settle(&o, &id, "included").await;
    assert_eq!(done.get("root"), Some(&Value::Null), "{done}");
}

/// Refusals carry their names: the relayer's own with their fields, and a revert
/// decoded on the wallet route; an identity with a batch queued is busy; a low balance
/// is a heartbeat and pauses relays.
#[tokio::test]
async fn refusals_carry_their_decoded_names() {
    let o = Onboarding::new(false).await;
    let mut underfunded = o.config();
    (underfunded.min_balance, underfunded.max_gas_limit) = (U256::MAX, GAS_LIMIT);
    let hour = Duration::from_secs(3600);
    let low = Server::start(&o, underfunded.clone(), &db("low"), hour).await;
    tokio::time::sleep(Duration::from_millis(600)).await; // no tick before an hour
    assert_eq!(
        low.call("/health", None).await.0,
        503,
        "healthy before a tick"
    );
    low.service.tick().await; // finds the balance low: a heartbeat all the same
    assert_eq!(
        low.call("/health", None).await.0,
        200,
        "unhealthy on a low balance"
    );
    assert_eq!(
        low.gauge("since_last_tick_seconds").await,
        0.0,
        "since start"
    );
    let (code, paused) = low.relay(&o.request_for(&o.onboarding()).await).await;
    assert_eq!((code, name(&paused)), (503, "Paused"), "{paused}");
    // Unticked: the balance not read low.
    let s = Server::start(&o, underfunded, &db("names"), hour).await;
    let (code, low) = s
        .relay(&o.request_for(&o.batch(o.repay(o.value))).await)
        .await;
    assert_eq!((code, name(&low)), (400, "RefundTooLow"), "{low}");
    let required = low["error"]["args"]["required"].as_str().unwrap();
    assert!(required.parse::<U256>().unwrap() > o.value, "{low}");
    let unclaimed = o.request_for(&o.onboarding()).await;
    let (code, quoted) = s.call("/v1/quote", Some(wire(&unclaimed))).await;
    let (_, relayed) = s.relay(&unclaimed).await;
    assert_eq!(quoted, relayed);
    assert_eq!((code, name(&quoted)), (400, "NothingHeld"), "{quoted}");
    assert_eq!(quoted["error"]["contract"], "HandleEscrow");
    let limits = Limits {
        timeout: Duration::from_nanos(1),
        concurrency: 1,
    };
    let every = Duration::from_secs(3600);
    let slow = Server::within(&o, o.config(), &db("slow"), every, limits).await;
    let timed_out = slow.call("/v1/quote", Some(wire(&unclaimed))).await.0;
    let health = slow.call("/health", None).await.0; // outside the limits
    assert_eq!((timed_out, health), (408, 503));
    let unsupported = Config {
        supported_releases: vec![2],
        ..o.config()
    };
    let capped = |max: U256| Config {
        max_value: Some(max),
        ..o.config()
    };
    let at = Server::start(&o, capped(o.value), &db("at-max"), every).await;
    let (_, quoted) = at.call("/v1/quote", Some(wire(&unclaimed))).await;
    assert_eq!(name(&quoted), "NothingHeld", "{quoted}");
    let max = o.value - U256::ONE;
    let under = Server::start(&o, capped(max), &db("under-max"), every).await;
    let (_, config) = under.call("/v1/config", None).await;
    assert_eq!(config["maxValue"], max.to_string());
    let (code, quoted) = under.call("/v1/quote", Some(wire(&unclaimed))).await;
    let (_, relayed) = under.relay(&unclaimed).await;
    assert_eq!(quoted, relayed);
    assert_eq!((code, name(&quoted)), (400, "ValueTooHigh"), "{quoted}");
    assert_eq!(quoted["error"]["args"]["max"], max.to_string());
    let unsponsored = Config {
        sponsor_onboarding: false,
        ..o.config()
    };
    let l1 = Server::start(&o, unsponsored, &db("unsponsored"), every).await;
    let (code, quoted) = l1.call("/v1/quote", Some(wire(&unclaimed))).await;
    let (_, relayed) = l1.relay(&unclaimed).await;
    assert_eq!(quoted, relayed);
    assert_eq!(
        (code, name(&quoted)),
        (400, "OnboardingUnsponsored"),
        "{quoted}"
    );
    let newer = Server::start(&o, unsupported, &db("newer"), every).await;
    let (code, release) = newer.relay(&unclaimed).await;
    assert_eq!((code, name(&release)), (400, "UnsupportedRelease"));
    assert_eq!(release["error"]["args"]["version"], 1);
    let (code, bad) = s.call("/v1/quote", Some(json!({"wallet": 1}))).await;
    assert_eq!((code, name(&bad)), (400, "BadRequest"));
    let (_, config) = s.call("/v1/config", None).await;
    let max = config["maxGasLimit"].as_u64().unwrap();
    assert_eq!(config["feePercent"], 10);
    assert_eq!(config["maxTransactionBytes"], 131_072);
    assert_eq!(config["registry"], json!(o.stack.wallet_registry));
    assert_eq!(config["queueWaitSeconds"], o.config().queue_wait.as_secs());
    assert_eq!(config["sessionGasLimit"], o.config().session_gas_limit);
    assert_eq!(config["repayGasLimit"], o.config().repay_gas_limit);
    assert_eq!(config["signInGasLimit"], config["maxGasLimit"]);
    let (_, unsponsored) = l1.call("/v1/config", None).await;
    let (session, login) = (o.config().session_gas_limit, o.config().login_gas);
    assert_eq!(unsponsored["loginGas"], login);
    assert_eq!(unsponsored["maxLogins"], 2);
    assert_eq!(unsponsored["signInGasLimit"], session + login);
    let mut over = wire(&unclaimed);
    over["gasLimit"] = (max + 1).into();
    let (code, high) = s.call("/v1/relay", Some(over)).await;
    assert_eq!(
        (code, name(&high), &high["error"]["args"]["max"]),
        (400, "GasLimitTooHigh", &config["maxGasLimit"])
    );

    let mut calls = o.onboarding();
    calls.remove(2); // no claim: the wallet pays the refund from its own funds
    o.set_balance(o.wallet, o.refund() * U256::from(2)).await;
    let (code, first) = s.relay(&o.request_for(&calls).await).await;
    assert_eq!(code, 202, "{first}");
    calls[2] = o.repay(o.refund() + U256::ONE);
    let (code, busy) = s.relay(&o.request_for(&calls).await).await;
    assert_eq!((code, name(&busy)), (409, "IdentityBusy"));
    assert_eq!(busy["error"]["args"]["id"], first["id"]);
    let (code, unknown) = s.call(&format!("/v1/relay/{}", B256::ZERO), None).await;
    assert_eq!((code, name(&unknown)), (404, "UnknownRequest"));
}

/// With every permit held by a half-sent body for `request_timeout`, config and status
/// still answer at once.
#[tokio::test]
async fn a_half_sent_request_holds_neither_config_nor_status() {
    use tokio::io::AsyncWriteExt;
    let o = Onboarding::new(false).await;
    let relayer = Relayer::start(o.relayer.clone(), o.config(), &db("permit"))
        .await
        .unwrap();
    let service = Service::new(relayer, Duration::from_secs(5));
    let bind = || tokio::net::TcpListener::bind("127.0.0.1:0");
    let (api, metrics) = (bind().await.unwrap(), bind().await.unwrap());
    let at = api.local_addr().unwrap();
    let limits = Limits {
        timeout: Duration::from_secs(20),
        concurrency: 1,
    };
    let hour = Duration::from_secs(3600);
    let never = std::future::pending();
    let served = tokio::spawn(serve(service, hour, limits, (api, metrics), never));
    let mut half = tokio::net::TcpStream::connect(at).await.unwrap();
    let head = "POST /v1/relay HTTP/1.1\r\nhost: x\r\ncontent-length: 100\r\n\r\n{";
    half.write_all(head.as_bytes()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let url = format!("http://{at}");
    let soon = Duration::from_secs(5);
    let config = reqwest::get(format!("{url}/v1/config"));
    let config = tokio::time::timeout(soon, config)
        .await
        .expect("config held");
    assert_eq!(config.unwrap().status(), 200);
    let status = reqwest::get(format!("{url}/v1/relay/{}", B256::ZERO));
    let status = tokio::time::timeout(soon, status)
        .await
        .expect("status held");
    assert_eq!(status.unwrap().status(), 404);
    served.abort();
    drop(half);
}

/// At shutdown, a half-sent request and one with unfinished headers hold the drain no
/// longer than `request_timeout`.
#[tokio::test]
async fn a_half_sent_request_holds_no_shutdown() {
    use tokio::io::AsyncWriteExt;
    let o = Onboarding::new(false).await;
    let relayer = Relayer::start(o.relayer.clone(), o.config(), &db("half"))
        .await
        .unwrap();
    let service = Service::new(relayer, Duration::from_secs(5));
    let bind = || tokio::net::TcpListener::bind("127.0.0.1:0");
    let (api, metrics) = (bind().await.unwrap(), bind().await.unwrap());
    let at = api.local_addr().unwrap();
    let limits = Limits {
        timeout: Duration::from_secs(1),
        concurrency: 1,
    };
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let shutdown = async move { drop(stopped.await) };
    let hour = Duration::from_secs(3600);
    let served = tokio::spawn(serve(service, hour, limits, (api, metrics), shutdown));
    let mut half = tokio::net::TcpStream::connect(at).await.unwrap();
    let head = "POST /v1/relay HTTP/1.1\r\nhost: x\r\ncontent-length: 100\r\n\r\n{";
    half.write_all(head.as_bytes()).await.unwrap();
    // Its headers unfinished: no handler runs, so no request timeout ends it.
    let mut headless = tokio::net::TcpStream::connect(at).await.unwrap();
    headless
        .write_all(b"POST /v1/relay HTTP/1.1\r\nhost: x\r\n")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    stop.send(()).unwrap();
    let drained = tokio::time::timeout(Duration::from_secs(5), served).await;
    drained
        .expect("held past request_timeout")
        .unwrap()
        .unwrap();
    drop((half, headless));
}

/// A loss is its identity's debt. With no wallet yet, its quote names the debt and a
/// surcharge while the ledger is short, and its next onboarding, its refund covering
/// both, repays it; the ledger counts what each send spent and was repaid. With a
/// wallet, a sign-in repays it: `RefundTooLow` unless its refund covers the debt.
#[tokio::test]
async fn a_loss_is_owed_until_an_onboarding_repays_it() {
    let (o, path) = (Onboarding::new(true).await, db("debt"));
    let s = Server::start(&o, o.config(), &path, Duration::from_secs(3600)).await;
    let first = s.unrefunded(&o, "60006000fd").await; // REVERT: mined, status 0
    s.past_lag(&o).await;
    o.set_code(o.wallet, "").await; // its batch reverted: the wallet was not created
    assert_eq!(s.gauge("debt_wei").await, f64::from(first));
    let request = o.request_for(&o.onboarding()).await;
    let (code, quote) = s.call("/v1/quote", Some(wire(&request))).await;
    assert_eq!(code, 200, "{quote}");
    assert_eq!(wei(&quote, "debt"), first);
    let surcharge = wei(&quote, "minRefund") * U256::from(10) / U256::from(100);
    assert_eq!(wei(&quote, "surcharge"), surcharge);
    let short = o.request_for(&o.batch(o.repay(o.value + first))).await;
    let latest = o.owner.get_block_by_number(Default::default()).await;
    let base = latest.unwrap().unwrap().header.base_fee_per_gas.unwrap();
    let (code, low) = s.relay(&short).await;
    assert_eq!((code, name(&low)), (400, "RefundTooLow"), "{low}");
    // The check's price: its gas limit at the floor, the base fee grown over the window.
    let floor = relayer::config::Eip1559::L1.grow(base.into(), 5);
    let price = U256::from(short.gas_limit) * U256::from(floor);
    let surcharge = price * U256::from(o.config().fee_percent) / U256::from(100);
    assert_eq!(
        wei(&low["error"]["args"], "required"),
        o.value + price + surcharge + first,
        "{low}"
    );
    let (code, accepted) = s.relay(&request).await;
    assert_eq!(code, 202, "{accepted}");
    // Queued owing the debt and the surcharge, its fee cap from the rest of R.
    let ledger = rusqlite::Connection::open(&path).unwrap();
    let sql = "SELECT net, l1, owed, surcharge, tx FROM identities";
    let word =
        |r: &rusqlite::Row, i| r.get::<_, Vec<u8>>(i).map(|w| U256::from_be_slice(&w));
    let row = |r: &rusqlite::Row| {
        Ok((
            [word(r, 0)?, word(r, 1)?, word(r, 2)?, word(r, 3)?],
            r.get::<_, String>(4)?,
        ))
    };
    let ([net, l1, owed, surcharge], tx) = ledger.query_row(sql, [], row).unwrap();
    assert_eq!(owed, first);
    assert!(surcharge > U256::ZERO, "no surcharge while short");
    let tx: TransactionRequest = serde_json::from_str(&tx).unwrap();
    let cap = (net - owed - surcharge - l1) / U256::from(tx.gas.unwrap());
    assert_eq!(U256::from(tx.max_fee_per_gas.unwrap()), cap);
    let done = s.settle(&o, &accepted["id"], "included").await;
    assert_eq!(done["reverted"], false, "{done}");
    let stats = stats(&path).unwrap();
    let spent = first + cost(&o, &done).await;
    assert_eq!(
        (stats.debt, stats.spent, stats.repaid),
        (U256::ZERO, spent, o.refund() - o.value)
    );
    s.past_lag(&o).await;
    // A refund that pays a new device's sign-in, short of the debt beside it.
    let (pays, debt) = (
        o.value + U256::from(CLAIMED / 100),
        U256::from(CLAIMED / 100),
    );
    owe(&path, o.identity(), debt);
    let signing_in = async |n, refund| {
        let k = PrivateKeySigner::random();
        let calls = vec![o.login(&key_of(&k), n), o.repay(refund)];
        let b = Batch(calls, o.value, vec![&k], None);
        let draft = relayer::quote::Draft {
            wallet: o.wallet,
            create: None,
            data: o.authorize(&b, None).await,
        };
        let config = o.config();
        let q = draft.quote_with(&o.relayer, &config, owing_nothing);
        let q = q.await.unwrap();
        let data = o.authorize(&b, Some(&q.call_gas)).await;
        o.request_at(&data, q.gas_limit).await
    };
    let (code, low) = s.relay(&signing_in(2, pays).await).await;
    assert_eq!((code, name(&low)), (400, "RefundTooLow"), "{low}");
    assert!(
        wei(&low["error"]["args"], "required") > o.value + debt,
        "{low}"
    );
    let (code, accepted) = s.relay(&signing_in(3, pays + debt).await).await;
    assert_eq!(code, 202, "{accepted}");
    let done = s.settle(&o, &accepted["id"], "included").await;
    assert_eq!(done["reverted"], false, "{done}");
    let debt = relayer::stats::stats(&path).unwrap().debt;
    assert_eq!(debt, U256::ZERO, "the sign-in left a debt");
}

/// A repay that does not repay, here an onboarding of an identity with a debt that
/// reverts, ends the identity's sponsorship, quoted or relayed.
#[tokio::test]
async fn a_failed_repay_ends_the_identitys_sponsorship() {
    let (o, path) = (Onboarding::new(true).await, db("repay-failed"));
    let s = Server::start(&o, o.config(), &path, Duration::from_secs(3600)).await;
    for _ in 0..2 {
        s.unrefunded(&o, "60006000fd").await;
        s.past_lag(&o).await;
        o.set_code(o.wallet, "").await;
    }
    let request = o.request_for(&o.onboarding()).await;
    let (code, refused) = s.call("/v1/quote", Some(wire(&request))).await;
    assert_eq!((code, name(&refused)), (403, "RepayFailed"), "{refused}");
    let (code, refused) = s.relay(&request).await;
    assert_eq!((code, name(&refused)), (403, "RepayFailed"), "{refused}");
}

/// A failed repay that a reorg re-books as refunded clears `RepayFailed`, and the
/// ledger's total debt follows its identity's.
#[tokio::test]
async fn a_failed_repay_rebooked_as_refunded_is_sponsored_again() {
    let (o, path) = (Onboarding::new(true).await, db("repay-rebooked"));
    let s = Server::start(&o, o.config(), &path, Duration::from_secs(3600)).await;
    s.unrefunded(&o, "60006000fd").await;
    s.past_lag(&o).await;
    o.set_code(o.wallet, "").await;
    let snapshot = o.owner.anvil_snapshot().await.unwrap();
    let repay = o.request_for(&o.onboarding()).await;
    let (code, accepted) = s.relay(&repay).await;
    assert_eq!(code, 202, "{accepted}");
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    s.service.tick().await;
    o.set_code(o.wallet, "60006000fd").await;
    let done = s.settle(&o, &accepted["id"], "included").await;
    assert_eq!(done["reverted"], true, "{done}");
    o.set_code(o.wallet, "").await;
    let probe = o.request_for(&o.onboarding()).await;
    let (code, refused) = s.relay(&probe).await;
    assert_eq!((code, name(&refused)), (403, "RepayFailed"), "{refused}");
    let owing = stats(&path).unwrap().debt;
    assert!(owing > U256::ZERO);
    assert_eq!(owing, debts(&path), "the total drifted from the debts");
    assert!(o.owner.anvil_revert(snapshot).await.unwrap());
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let done = s.settle(&o, &accepted["id"], "included").await;
    assert_eq!(done["reverted"], false, "{done}");
    let stats = stats(&path).unwrap();
    assert_eq!((stats.debt, debts(&path)), (U256::ZERO, U256::ZERO));
    s.past_lag(&o).await;
    let (code, served) = s.relay(&o.new_device(2).await).await;
    assert_eq!(code, 202, "{served}");
}

/// A repay that landed refunded and that a reorg re-books as unpaid owes its debt
/// again with its send's cost, and counts no repay.
#[tokio::test]
async fn a_repay_rebooked_as_unpaid_owes_its_debt_again() {
    let (o, path) = (Onboarding::new(true).await, db("repay-unbooked"));
    let s = Server::start(&o, o.config(), &path, Duration::from_secs(3600)).await;
    let ledger = rusqlite::Connection::open(&path).unwrap();
    let repays = || {
        let sql = "SELECT repays FROM nodes";
        ledger.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap()
    };
    let first = s.unrefunded(&o, "60006000fd").await;
    s.past_lag(&o).await;
    o.set_code(o.wallet, "").await;
    let snapshot = o.owner.anvil_snapshot().await.unwrap();
    let (code, accepted) = s.relay(&o.request_for(&o.onboarding()).await).await;
    assert_eq!(code, 202, "{accepted}");
    let done = s.settle(&o, &accepted["id"], "included").await;
    assert_eq!(done["reverted"], false, "{done}");
    assert_eq!((stats(&path).unwrap().debt, repays()), (U256::ZERO, 1));
    assert!(o.owner.anvil_revert(snapshot).await.unwrap());
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    s.service.tick().await;
    o.set_code(o.wallet, "60006000fd").await; // REVERT: mined, status 0
    let done = s.settle(&o, &accepted["id"], "included").await;
    assert_eq!(done["reverted"], true, "{done}");
    let owing = first + cost(&o, &done).await;
    assert_eq!((stats(&path).unwrap().debt, repays()), (owing, 0));
    assert_eq!(debts(&path), owing, "the total drifted from the debts");
}

/// With per-IP limits on, a relay names its client in `X-Forwarded-For` or is
/// refused. A batch that does not repay holds its client's IP: identities that never
/// repaid are `ClientHeld` from it, while other IPs, and an identity that repaid, are
/// served.
#[tokio::test]
async fn per_ip_limits_hold_a_client_whose_batch_did_not_repay() {
    let (mut o, path) = (Onboarding::new(true).await, db("per-ip"));
    let config = Config {
        per_ip: Some(relayer::config::PER_IP_GAS.parse().unwrap()),
        ..o.config()
    };
    let s = Server::start(&o, config, &path, Duration::from_secs(3600)).await;
    let (a, b) = (Some("203.0.113.7"), Some("198.51.100.4"));
    let (code, unnamed) = s.relay(&o.request_for(&o.onboarding()).await).await;
    assert_eq!((code, name(&unnamed)), (400, "BadRequest"), "{unnamed}");
    o.other_identity(1).await;
    let (code, accepted) = s.relay_from(&o.request_for(&o.onboarding()).await, b).await;
    assert_eq!(code, 202, "{accepted}");
    s.settle(&o, &accepted["id"], "included").await;
    o.other_identity(2).await;
    s.unrefunded_from(&o, "60006000fd", a).await;
    o.set_code(o.wallet, "").await;
    s.past_lag(&o).await;
    let ledger = rusqlite::Connection::open(&path).unwrap();
    let until: u64 = ledger
        .query_row("SELECT until FROM ip_holds", [], |r| r.get(0))
        .unwrap();
    let request = o.request_for(&o.onboarding()).await;
    let held = s.relay_from(&request, a).await;
    assert_eq!((held.0, name(&held.1)), (429, "ClientHeld"), "{}", held.1);
    assert_eq!(held.1["error"]["args"]["until"], until);
    let full = "UPDATE windows SET units = 1000000000 WHERE dimension = 'ip-gas' \
                AND client_key = '198.51.100.4'";
    ledger.execute(full, []).unwrap();
    let (code, refused) = s.relay_from(&request, b).await;
    assert_eq!((code, name(&refused)), (429, "WindowFull"), "{refused}");
    assert!(refused["error"]["args"]["until"].as_u64().unwrap() % 3600 == 0);
    ledger.execute("DELETE FROM windows", []).unwrap();
    assert_eq!(s.relay_from(&request, b).await.0, 202, "held from B");
    o.other_identity(1).await;
    let (code, served) = s.relay_from(&o.new_device(2).await, a).await;
    assert_eq!(code, 202, "repaid, yet held: {served}");
}

/// An unpaid batch a reorg removes and lands unpaid again keeps its client's hold
/// to its first end.
#[tokio::test]
async fn a_rebooked_unpaid_batch_keeps_its_hold() {
    let (o, path) = (Onboarding::new(true).await, db("rehold"));
    let config = Config {
        per_ip: Some(relayer::config::PER_IP_GAS.parse().unwrap()),
        ..o.config()
    };
    let s = Server::start(&o, config, &path, Duration::from_secs(3600)).await;
    let ledger = rusqlite::Connection::open(&path).unwrap();
    let held = || {
        let sql = "SELECT until FROM ip_holds";
        ledger.query_row(sql, [], |r| r.get::<_, u64>(0)).unwrap()
    };
    let snapshot = o.owner.anvil_snapshot().await.unwrap();
    let request = o.request_for(&o.onboarding()).await;
    let (code, accepted) = s.relay_from(&request, Some("203.0.113.7")).await;
    assert_eq!(code, 202, "{accepted}");
    let unpaid = async || {
        o.owner.anvil_set_auto_mine(false).await.unwrap();
        s.service.tick().await;
        o.set_code(o.wallet, "60006000fd").await; // REVERT: mined, status 0
        let done = s.settle(&o, &accepted["id"], "included").await;
        assert_eq!(done["reverted"], true, "{done}");
    };
    unpaid().await;
    let until = held();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(o.owner.anvil_revert(snapshot).await.unwrap());
    unpaid().await;
    assert_eq!(held(), until, "the rebook extended the hold");
}

/// An unpaid batch a reorg re-books as paid releases its client's hold: a new
/// identity from that IP is served.
#[tokio::test]
async fn a_batch_rebooked_paid_releases_its_hold() {
    let (mut o, path) = (Onboarding::new(true).await, db("unhold"));
    let config = Config {
        per_ip: Some(relayer::config::PER_IP_GAS.parse().unwrap()),
        ..o.config()
    };
    let s = Server::start(&o, config, &path, Duration::from_secs(3600)).await;
    let a = Some("203.0.113.7");
    let snapshot = o.owner.anvil_snapshot().await.unwrap();
    let (code, accepted) = s.relay_from(&o.request_for(&o.onboarding()).await, a).await;
    assert_eq!(code, 202, "{accepted}");
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    s.service.tick().await;
    o.set_code(o.wallet, "60006000fd").await; // REVERT: mined, status 0
    let done = s.settle(&o, &accepted["id"], "included").await;
    assert_eq!(done["reverted"], true, "{done}");
    assert!(o.owner.anvil_revert(snapshot).await.unwrap());
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let done = s.settle(&o, &accepted["id"], "included").await;
    assert_eq!(done["reverted"], false, "{done}");
    o.owner.anvil_set_auto_mine(true).await.unwrap();
    o.other_identity(1).await;
    let (code, served) = s.relay_from(&o.request_for(&o.onboarding()).await, a).await;
    assert_eq!(code, 202, "held after a batch that repaid: {served}");
}

/// A browser's preflight of a relay is answered for any origin.
#[tokio::test]
async fn a_browser_preflight_is_allowed() {
    let (o, path) = (Onboarding::new(true).await, db("cors"));
    let s = Server::start(&o, o.config(), &path, Duration::from_secs(3600)).await;
    let preflight = reqwest::Client::new()
        .request(reqwest::Method::OPTIONS, format!("{}/v1/relay", s.url))
        .header("origin", "https://claim.example")
        .header("access-control-request-method", "POST")
        .header("access-control-request-headers", "content-type");
    let response = preflight.send().await.unwrap();
    assert_eq!(response.status(), 200);
    let headers = response.headers();
    assert_eq!(headers["access-control-allow-origin"], "*");
    assert!(headers["access-control-allow-methods"]
        .to_str()
        .unwrap()
        .contains("POST"));
}

impl Server {
    /// `request` relayed from `ip` and its send broadcast; then a stranger's copy of
    /// the same signed batch, outbidding the send, mined in the same block. The copy
    /// lands and pays the relayer its refund; the relayer's send reverts. Its status.
    async fn copied_ahead(
        &self,
        o: &Onboarding,
        request: &Request,
        ip: Option<&str>,
    ) -> Value {
        let (code, accepted) = self.relay_from(request, ip).await;
        assert_eq!(code, 202, "{accepted}");
        o.owner.anvil_set_auto_mine(false).await.unwrap();
        self.service.tick().await;
        let stranger = o.owner.get_accounts().await.unwrap()[0];
        let gwei = 1_000_000_000u128;
        let copy = o.outer(&request.data, o.value).await.with_from(stranger);
        let copy = copy
            .with_max_fee_per_gas(1000 * gwei)
            .with_max_priority_fee_per_gas(500 * gwei);
        let copy = *o.owner.send_transaction(copy).await.unwrap().tx_hash();
        let block = o.owner.get_block_number().await.unwrap();
        o.owner.evm_mine(None).await.unwrap();
        o.owner.anvil_set_auto_mine(true).await.unwrap();
        let landed = o
            .owner
            .get_transaction_receipt(copy)
            .await
            .unwrap()
            .unwrap();
        assert!(landed.status(), "the copy reverted");
        assert_eq!(landed.block_number, Some(block + 1));
        let done = self.settle(o, &accepted["id"], "included").await;
        assert_eq!(done["reverted"], true, "{done}");
        // Over that block the relayer's balance rose by R - value less its send's cost.
        let balance = |n: u64| o.owner.get_balance(o.relayer_address).block_id(n.into());
        let (parent, at) = (
            balance(block).await.unwrap(),
            balance(block + 1).await.unwrap(),
        );
        let net = o.refund() - o.value;
        assert!(
            at + cost(o, &done).await >= parent + net,
            "not repaid in its block"
        );
        done
    }
}

/// An identity with a debt signs an onboarding that repays it. A stranger copies the
/// broadcast batch and lands it first, so the relayer is paid R in that block and its
/// own send reverts. The identity repaid; its sponsorship does not end.
#[tokio::test]
async fn a_repay_a_stranger_lands_first_does_not_end_sponsorship() {
    let (o, path) = (Onboarding::new(true).await, db("copied-repay"));
    let s = Server::start(&o, o.config(), &path, Duration::from_secs(3600)).await;
    owe(&path, o.identity(), U256::from(LINK_FEE));
    let request = o.request_for(&o.onboarding()).await;
    s.copied_ahead(&o, &request, None).await;
    s.past_lag(&o).await;
    let (code, served) = s.relay(&o.new_device(2).await).await;
    assert_eq!(code, 202, "repaid in its block, yet refused: {served}");
}

/// A batch a stranger lands first pays the relayer its whole refund R, its own send
/// fronting no value: the ledger's `repaid` counts R.
#[tokio::test]
async fn a_batch_a_stranger_lands_first_counts_its_whole_refund() {
    let (o, path) = (Onboarding::new(true).await, db("copied-repaid"));
    let s = Server::start(&o, o.config(), &path, Duration::from_secs(3600)).await;
    let request = o.request_for(&o.onboarding()).await;
    let done = s.copied_ahead(&o, &request, None).await;
    assert!(o.value > U256::ZERO);
    let stats = stats(&path).unwrap();
    assert_eq!(
        (stats.spent, stats.repaid),
        (cost(&o, &done).await, o.refund())
    );
}

/// An honest onboarding that a stranger copies and lands first paid the relayer R in
/// its block: it holds no client IP, and a new identity from that IP is served.
#[tokio::test]
async fn a_batch_a_stranger_lands_first_holds_no_client_ip() {
    let (mut o, path) = (Onboarding::new(true).await, db("copied-held"));
    let config = Config {
        per_ip: Some(relayer::config::PER_IP_GAS.parse().unwrap()),
        ..o.config()
    };
    let s = Server::start(&o, config, &path, Duration::from_secs(3600)).await;
    let a = Some("203.0.113.7");
    let request = o.request_for(&o.onboarding()).await;
    s.copied_ahead(&o, &request, a).await;
    s.past_lag(&o).await;
    o.other_identity(1).await;
    let (code, served) = s.relay_from(&o.request_for(&o.onboarding()).await, a).await;
    assert_eq!(code, 202, "held after a batch that repaid: {served}");
}

impl Server {
    /// `request` relayed and its send broadcast, then dropped from the pool; a
    /// stranger's copy of the same signed batch lands alone in the next block and pays
    /// the relayer its refund. The id, the send's signed bytes and the copy's block.
    async fn copied_earlier(
        &self,
        o: &Onboarding,
        request: &Request,
    ) -> (Value, Bytes, u64) {
        let (code, accepted) = self.relay(request).await;
        assert_eq!(code, 202, "{accepted}");
        o.owner.anvil_set_auto_mine(false).await.unwrap();
        self.service.tick().await;
        let path = format!("/v1/relay/{}", accepted["id"].as_str().unwrap());
        let (_, sent) = self.call(&path, None).await;
        let hash: B256 = sent["txHashes"][0].as_str().unwrap().parse().unwrap();
        let raw = o.owner.get_raw_transaction_by_hash(hash).await.unwrap();
        o.owner.anvil_drop_transaction(hash).await.unwrap();
        let stranger = o.owner.get_accounts().await.unwrap()[0];
        let copy = o.outer(&request.data, o.value).await.with_from(stranger);
        let copy = *o.owner.send_transaction(copy).await.unwrap().tx_hash();
        o.owner.evm_mine(None).await.unwrap();
        let landed = o
            .owner
            .get_transaction_receipt(copy)
            .await
            .unwrap()
            .unwrap();
        assert!(landed.status(), "the copy reverted");
        (accepted, raw.unwrap(), landed.block_number.unwrap())
    }
}

/// A repay a stranger lands a block before the relayer's send, which then reverts with
/// no refund in its own block, is paid: its refund since the send's pinned block
/// counts. The debt is cleared, and the ledger's `repaid` counts R.
#[tokio::test]
async fn a_repay_a_stranger_lands_a_block_ahead_is_paid() {
    let (o, path) = (Onboarding::new(true).await, db("copied-earlier"));
    let s = Server::start(&o, o.config(), &path, Duration::from_secs(3600)).await;
    owe(&path, o.identity(), U256::from(LINK_FEE));
    let request = o.request_for(&o.onboarding()).await;
    let (accepted, send, block) = s.copied_earlier(&o, &request).await;
    let resent = o.owner.send_raw_transaction(&send).await.unwrap();
    let resent = *resent.tx_hash();
    o.owner.evm_mine(None).await.unwrap();
    o.owner.anvil_set_auto_mine(true).await.unwrap();
    let done = s.settle(&o, &accepted["id"], "included").await;
    assert_eq!(done["reverted"], true, "{done}");
    let landed = o.owner.get_transaction_receipt(resent).await.unwrap();
    assert_eq!(landed.unwrap().block_number, Some(block + 1));
    let spent = cost(&o, &done).await;
    let balance = |n: u64| o.owner.get_balance(o.relayer_address).block_id(n.into());
    let (parent, at) = (
        balance(block).await.unwrap(),
        balance(block + 1).await.unwrap(),
    );
    assert_eq!(at + spent, parent, "not its send's own block");
    let stats = stats(&path).unwrap();
    assert_eq!(
        (stats.debt, stats.spent, stats.repaid),
        (U256::ZERO, spent, o.refund())
    );
    s.past_lag(&o).await;
    let (code, served) = s.relay(&o.new_device(2).await).await;
    assert_eq!(code, 202, "repaid a block ahead, yet refused: {served}");
}

/// A repay a stranger lands before the relayer's send is cancelled is paid by its
/// refund since the send's pinned block: the cancel clears the debt, and the ledger's
/// `repaid` counts R.
#[tokio::test]
async fn a_cancel_after_a_strangers_copy_is_paid() {
    let (o, path) = (Onboarding::new(true).await, db("copied-cancel"));
    let s = Server::start(&o, o.config(), &path, Duration::from_secs(3600)).await;
    owe(&path, o.identity(), U256::from(LINK_FEE));
    let request = o.request_for(&o.onboarding()).await;
    let (accepted, ..) = s.copied_earlier(&o, &request).await;
    o.owner.anvil_set_auto_mine(true).await.unwrap();
    let done = s.settle(&o, &accepted["id"], "cancelled").await;
    let cancel: B256 = done["txHashes"][1].as_str().unwrap().parse().unwrap();
    let receipt = o.owner.get_transaction_receipt(cancel).await.unwrap();
    let stats = stats(&path).unwrap();
    assert_eq!(
        (stats.debt, stats.spent, stats.repaid),
        (U256::ZERO, gas_cost(&receipt.unwrap()), o.refund())
    );
}

/// A request that fails before its send costs the relayer nothing: its gas does not
/// stay counted in its client's window, and the client's next request is served.
#[tokio::test]
async fn a_request_that_fails_unsent_spends_none_of_its_clients_window() {
    let (o, path) = (Onboarding::new(true).await, db("unsent-window"));
    let probe = o.request_for(&o.onboarding()).await;
    let limit = o.limit(&probe.data, o.value).await;
    let room = limit + limit / 2;
    let config = Config {
        max_gas_limit: room,
        per_ip: Some(format!("{room}/1h").parse().unwrap()),
        ..o.config()
    };
    let s = Server::start(&o, config, &path, Duration::from_secs(3600)).await;
    let a = Some("203.0.113.7");
    let (now, calls) = (o.now().await, encode_executions(&o.onboarding()));
    let data = o.sign_until(calls, o.value, now, now + o.longest());
    let stale = Request {
        gas_limit: room,
        ..o.request(data)
    };
    let (code, accepted) = s.relay_from(&stale, a).await;
    assert_eq!(code, 202, "{accepted}");
    let late = now + o.longest() - 2;
    o.owner.anvil_set_next_block_timestamp(late).await.unwrap();
    o.owner.evm_mine(None).await.unwrap();
    s.service.tick().await;
    let path = format!("/v1/relay/{}", accepted["id"].as_str().unwrap());
    let (_, failed) = s.call(&path, None).await;
    assert_eq!(failed["status"], "failed", "{failed}");
    assert_eq!(o.relayer_nonce().await, 0, "sent");
    let fresh = Request {
        gas_limit: room,
        ..o.request_for(&o.onboarding()).await
    };
    let (code, served) = s.relay_from(&fresh, a).await;
    assert_eq!(code, 202, "nothing was sent, yet: {served}");
}

/// A request that failed unsent, checked and queued again, counts its gas in its
/// client's windows once.
#[tokio::test]
async fn a_failed_request_queued_again_counts_its_gas_once() {
    let (o, path) = (Onboarding::new(true).await, db("recounted"));
    let config = Config {
        per_ip: Some(relayer::config::PER_IP_GAS.parse().unwrap()),
        ..o.config()
    };
    let s = Server::start(&o, config, &path, Duration::from_secs(3600)).await;
    let a = Some("203.0.113.7");
    let ledger = rusqlite::Connection::open(&path).unwrap();
    let units = || {
        let sql = "SELECT units FROM windows ORDER BY window_secs";
        let mut units = ledger.prepare(sql).unwrap();
        let units = units.query_map([], |r| r.get::<_, u64>(0)).unwrap();
        units.map(Result::unwrap).collect::<Vec<_>>()
    };
    let request = o.request_for(&o.onboarding()).await;
    let (code, accepted) = s.relay_from(&request, a).await;
    assert_eq!(code, 202, "{accepted}");
    let once = units();
    let funded = o.owner.get_balance(o.relayer_address).await.unwrap();
    o.set_balance(o.relayer_address, U256::ONE).await;
    s.service.tick().await;
    let status = format!("/v1/relay/{}", accepted["id"].as_str().unwrap());
    let (_, failed) = s.call(&status, None).await;
    assert_eq!(failed["error"]["name"], "RelayerUnderfunded", "{failed}");
    assert_eq!(failed["error"]["args"]["balance"], "1", "{failed}");
    o.set_balance(o.relayer_address, funded).await;
    assert_eq!(s.relay_from(&request, a).await.0, 202);
    assert_eq!(units(), once, "counted twice");
}

/// A request charged at its worst, its receipt unparsed, then queued again from
/// another client and failed unsent, leaves its first attempt's gas in its first
/// client's windows.
#[tokio::test]
async fn a_retry_failed_unsent_keeps_the_first_attempts_gas_counted() {
    let (o, path) = (Onboarding::new(true).await, db("forget"));
    let config = Config {
        per_ip: Some(relayer::config::PER_IP_GAS.parse().unwrap()),
        ..o.config()
    };
    let s = Server::start(&o, config, &path, Duration::from_secs(3600)).await;
    let ledger = rusqlite::Connection::open(&path).unwrap();
    let windows = || {
        let sql = "SELECT client_key, window_secs, units FROM windows \
                   WHERE dimension = 'ip-gas' ORDER BY client_key, window_secs";
        let mut rows = ledger.prepare(sql).unwrap();
        let rows = rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)));
        rows.unwrap()
            .map(Result::unwrap)
            .collect::<Vec<(String, u64, u64)>>()
    };
    let request = o.request_for(&o.onboarding()).await;
    let (code, accepted) = s.relay_from(&request, Some("203.0.113.7")).await;
    assert_eq!(code, 202, "{accepted}");
    let first = windows();
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    s.service.tick().await;
    o.set_code(o.wallet, "60006000fd").await; // REVERT: mined, status 0
    o.owner.evm_mine(None).await.unwrap();
    o.owner.anvil_set_auto_mine(true).await.unwrap();
    let garble = "UPDATE identities SET send = x'00'";
    ledger.execute(garble, []).unwrap();
    for _ in 0..o.config().node_error_ticks {
        s.service.tick().await;
    }
    let status = format!("/v1/relay/{}", accepted["id"].as_str().unwrap());
    let (_, worst) = s.call(&status, None).await;
    assert_eq!(worst["error"]["name"], "Node", "{worst}");
    o.set_code(o.wallet, "").await;
    let (code, again) = s.relay_from(&request, Some("198.51.100.4")).await;
    assert_eq!(code, 202, "{again}");
    o.set_balance(o.relayer_address, U256::ONE).await;
    s.service.tick().await;
    let (_, failed) = s.call(&status, None).await;
    assert_eq!(failed["error"]["name"], "RelayerUnderfunded", "{failed}");
    let kept = windows().into_iter().filter(|w| first.contains(w));
    assert_eq!(
        kept.collect::<Vec<_>>(),
        first,
        "the first attempt's gas released"
    );
}

/// A ledger that fails a write refuses the relay for now, as `503 Node`.
#[tokio::test]
async fn a_failing_ledger_refuses_the_relay_for_now() {
    let o = Onboarding::new(true).await;
    let path = db("ledger");
    let s = Server::start(&o, o.config(), &path, Duration::from_secs(3600)).await;
    let ledger = rusqlite::Connection::open(&path).unwrap();
    let down = "CREATE TRIGGER down BEFORE INSERT ON identities \
                BEGIN SELECT RAISE(FAIL, 'down'); END";
    ledger.execute(down, []).unwrap();
    let (code, refused) = s.relay(&o.request_for(&o.onboarding()).await).await;
    assert_eq!((code, name(&refused)), (503, "Node"), "{refused}");
}
