    use super::*;
    use crate::{server::{Activity, AllowedHosts, KodiListeners, router}, snapshot::Snapshot};
    use std::{net::SocketAddr, sync::Arc};
    use tokio::{net::TcpListener, sync::{mpsc, watch}};

    #[tokio::test]
    async fn secondary_http_serves_kodi_rpc_and_artwork_without_exposing_the_controller() {
        let main = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let kodi = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let main_addr = main.local_addr().unwrap();
        let hosts = AllowedHosts::new(main_addr, None).unwrap();
        let allowed = hosts.with_port(kodi.local_addr().unwrap().port());
        let main_url = hosts.base_url();
        let kodi_url = allowed.base_url();
        let (_snapshots, rx) = watch::channel(Arc::new(Snapshot::from_json(json!({
            "current":"playing", "playback_active":true, "active_playlist":"main",
            "player":{"status":"playing","duration":120},
            "device":{"display":true},
            "queue":[{"key":"playing","id":"abcdefghijk","title":"Now playing"}],
            "playlists":[{"key":"main","name":"Queue","items":[
                {"key":"playing","id":"abcdefghijk","title":"Now playing"}
            ]}],
        }))));
        let (screen, mut captures) = mpsc::channel(1);
        let (commands, mut playback) = mpsc::channel(1);
        let (app, _) = router(
            hosts,
            commands,
            rx,
            screen,
            Activity::default(),
            Arc::default(),
            crate::immich::Photos::default(),
            KodiListeners {
                http: Some((kodi, allowed)),
                ..KodiListeners::default()
            },
        );
        let server = tokio::spawn(async move { axum::serve(main, app).await.unwrap() });

        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let send = |request: reqwest::RequestBuilder| async move { request.send().await.unwrap() };
        let jsonrpc = format!("{kodi_url}/jsonrpc");
        let permission = json!({"jsonrpc":"2.0","id":1,"method":"JSONRPC.Permission"});
        let get_rpc = |request: &Value| {
            client
                .get(&jsonrpc)
                .query(&[("request", request.to_string())])
        };
        let post = |request: &Value| client.post(&jsonrpc).json(request);
        let read = send(get_rpc(&permission))
            .await
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(read["result"]["ControlPower"], false);
        let calls = json!([
            permission,
            {"jsonrpc":"2.0","id":2,"method":"Player.GetItem",
             "params":{"playerid":1,"properties":["thumbnail"]}}
        ]);
        let rpc = send(post(&calls)).await;
        assert_eq!(rpc.status(), StatusCode::OK);
        assert_eq!(rpc.headers()["x-content-type-options"], "nosniff");
        let rpc: Value = rpc.json().await.unwrap();
        assert_eq!(rpc[0]["result"]["ControlPower"], true);
        let item = &rpc[1]["result"]["item"];
        assert_eq!(item["label"], "Now playing");
        let image = percent_encoding::utf8_percent_encode(
            item["thumbnail"].as_str().unwrap(),
            percent_encoding::NON_ALPHANUMERIC,
        );
        let artwork = || client.get(format!("{kodi_url}/image/{image}"));
        let mut jpeg = io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(1, 1)
            .write_to(&mut jpeg, image::ImageFormat::Jpeg)
            .unwrap();
        let jpeg = jpeg.into_inner();
        let (frame, ()) = tokio::join!(send(artwork()), async {
            let capture = time::timeout(Duration::from_secs(2), captures.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(!capture.preview);
            capture.reply.send(Ok(jpeg.clone())).unwrap();
        });
        assert_eq!(frame.status(), StatusCode::OK);
        assert_eq!(frame.headers()[header::CONTENT_TYPE], "image/jpeg");
        assert_eq!(frame.bytes().await.unwrap().as_ref(), jpeg.as_slice());

        let seek = json!({"jsonrpc":"2.0","id":3,"method":"Player.Seek",
            "params":{"playerid":1,"value":{"percentage":25}}});
        let (response, ()) = tokio::join!(send(post(&seek)), async {
            let (command, reply) = time::timeout(Duration::from_secs(2), playback.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                command,
                crate::controller::Request::Command(
                    json!({"op":"seek","position":30.0,"key":"playing","_client":"Kodi"})
                )
            );
            // Playback can advance between the adapter reading the clock and
            // the controller processing the command. Do not retry on the next clip.
            reply
                .send(Err(anyhow::anyhow!("Current clip changed")))
                .unwrap();
        });
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"]["code"],
            -32100
        );
        assert!(matches!(
            playback.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        let state = send(client.get(format!("{main_url}/api/state")))
            .await
            .error_for_status()
            .unwrap();
        assert_eq!(state.headers()[header::CONTENT_TYPE], "application/json");
        let state: Value = state.json().await.unwrap();
        assert_eq!(state["current"], "playing");
        assert_eq!(state["player"]["duration"], 120);
        for path in [
            "/",
            "/api/state",
            "/api/download",
            "/api/photos/config",
            "/grab",
            "/web/about",
        ] {
            assert_eq!(
                send(client.get(format!("{kodi_url}{path}"))).await.status(),
                StatusCode::NOT_FOUND,
                "{path}",
            );
        }
        let denied = send(post(&calls).header(header::HOST, main_addr.to_string())).await;
        assert_eq!(denied.status(), StatusCode::MISDIRECTED_REQUEST);
        assert_eq!(
            denied.headers()["cross-origin-resource-policy"],
            "same-origin"
        );
        assert_eq!(
            send(post(&calls).header(header::ORIGIN, &main_url))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send(artwork().header("sec-fetch-site", "cross-site"))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send(
                client
                    .post(&jsonrpc)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(vec![b' '; MAX_MESSAGE + 1])
            )
            .await
            .status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        server.abort();
    }

    #[tokio::test]
    async fn tv_power_rpc_is_readable_without_granting_write_access() {
        async fn response(request: reqwest::RequestBuilder) -> Value {
            request
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap()
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hosts = AllowedHosts::new(listener.local_addr().unwrap(), None).unwrap();
        let url = format!("{}/jsonrpc", hosts.base_url());
        let (tx, mut commands) = mpsc::channel(1);
        let (snapshots, rx) = watch::channel(Arc::new(Snapshot::default()));
        let (app, _) = router(
            hosts,
            tx,
            rx,
            mpsc::channel(1).0,
            Activity::default(),
            Arc::default(),
            crate::immich::Photos::default(),
            KodiListeners::default(),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let get = |request: Value| http.get(&url).query(&[("request", request.to_string())]);
        let post = |request: Value| http.post(&url).json(&request);
        let call =
            |method: &str, params| json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
        let state = call("LineUp.GetTVPower", json!({}));
        let caps = call(
            "System.GetProperties",
            json!({"properties":["cansuspend","canshutdown","canhibernate","canreboot"]}),
        );
        let permission = call("JSONRPC.Permission", json!({}));
        let introspect = call(
            "JSONRPC.Introspect",
            json!({"getmetadata":true,"filter":{"type":"namespace","id":"System"}}),
        );
        let addon = |args| {
            call(
                "Addons.ExecuteAddon",
                json!({"addonid":"script.json-cec","params":args}),
            )
        };
        let input = |action| call("Input.ExecuteAction", json!({"action":action}));

        assert_eq!(
            response(get(state.clone())).await["result"],
            json!({"power":"unavailable","power_error":null})
        );
        for power in ["on", "sleeping", "waking", "unavailable", "standby"] {
            let error = (power == "unavailable").then_some("HDMI-CEC disconnected");
            snapshots.send_replace(Arc::new(Snapshot::from_json(
                json!({"tv":{"power":power,"power_error":error}}),
            )));
            let result = response(get(json!([state, caps]))).await;
            assert_eq!(
                result[0]["result"],
                json!({"power":power,"power_error":error})
            );
            assert_eq!(
                result[1]["result"],
                json!({
                    "cansuspend":power != "unavailable","canshutdown":power != "unavailable",
                    "canhibernate":false,"canreboot":false
                })
            );
        }
        let readable = response(get(json!([permission, introspect]))).await;
        let writable = response(post(json!([permission, introspect]))).await;
        assert_eq!(readable[0]["result"]["ControlPower"], false);
        assert_eq!(writable[0]["result"]["ControlPower"], true);
        for method in ["System.Suspend", "System.Shutdown"] {
            assert!(readable[1]["result"]["methods"].get(method).is_none());
            assert_eq!(
                writable[1]["result"]["methods"][method]["permission"],
                "ControlPower"
            );
        }

        let power = |request, action| {
            (
                request,
                json!({"op":"tv_power","action":action,"_client":"Kodi"}),
            )
        };
        let writes = [
            power(call("System.Suspend", json!([])), "standby"),
            power(call("System.Shutdown", json!({})), "standby"),
            power(
                call("LineUp.SetTVPower", json!({"action":"standby"})),
                "standby",
            ),
            power(call("LineUp.SetTVPower", json!({"action":"wake"})), "wake"),
            power(addon(json!({"command":"activate"})), "wake"),
            power(addon(json!({"command":"standby"})), "standby"),
            power(addon(json!({"command":"toggle"})), "wake"),
            power(input("CECStandby"), "standby"),
            power(input("CECActivateSource"), "wake"),
            power(input("CECToggleState"), "wake"),
            power(input("power"), "wake"),
            (
                input("left"),
                json!({"op":"remote","key":"left","_client":"Kodi"}),
            ),
        ];
        let batch = Value::Array(writes.iter().map(|(call, _)| call.clone()).collect());
        let denied = response(get(batch.clone())).await;
        assert_eq!(denied.as_array().unwrap().len(), writes.len());
        assert!(
            denied
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["error"]["code"] == -32601)
        );
        let (accepted, ()) = tokio::join!(response(post(batch)), async {
            for (_, expected) in &writes {
                let (command, reply) = time::timeout(Duration::from_secs(2), commands.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    command,
                    crate::controller::Request::Command(expected.clone())
                );
                reply.send(Ok(json!({}))).unwrap();
            }
        });
        assert_eq!(accepted.as_array().unwrap().len(), writes.len());
        assert!(
            accepted
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["result"] == "OK")
        );

        let rejected = response(post(json!([
            call("System.Reboot", json!({})),
            call("System.Hibernate", json!({})),
            call("System.Shutdown", json!({"target":"host"})),
            call("LineUp.SetTVPower", json!({"action":"toggle"})),
            input("CECStandby(host)"),
            input("RunScript(script.json-cec)"),
            addon(json!({"command":"activate","target":"host"})),
            addon(json!({"command":"stop_and_standby"})),
            addon(json!(["command=activate"])),
        ])))
        .await;
        assert_eq!(rejected[0]["error"]["code"], -32601);
        assert_eq!(rejected[1]["error"]["code"], -32601);
        for result in &rejected.as_array().unwrap()[2..] {
            assert_eq!(result["error"]["code"], -32602);
        }
        snapshots.send_replace(Arc::new(Snapshot::from_json(
            json!({"tv":{"power":"unavailable"}}),
        )));
        let result = response(post(addon(json!({"command":"toggle"})))).await;
        assert_eq!(result["error"]["code"], -32000);
        assert!(matches!(
            commands.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        snapshots.send_replace(Arc::new(Snapshot::from_json(json!({"tv":{"power":"on"}}))));
        let (failed, ()) = tokio::join!(response(post(input("power"))), async {
            let (command, reply) = time::timeout(Duration::from_secs(2), commands.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                command,
                crate::controller::Request::Command(
                    json!({"op":"tv_power","action":"standby","_client":"Kodi"})
                )
            );
            reply
                .send(Err(anyhow::anyhow!("HDMI-CEC is busy")))
                .unwrap();
        });
        assert_eq!(failed["error"]["code"], -32100);
        server.abort();
    }

    #[test]
    fn screen_art_expires_without_exposing_private_items_or_accepting_paths() {
        let mut state = json!({"current":"private-key", "player":{"status":"loading"}});
        let loading = screen_art(view::View(&Snapshot::from_json(state.clone())), 100);
        state["player"]["status"] = json!("playing");
        let playing_view = Snapshot::from_json(state.clone());
        let playing = screen_art(view::View(&playing_view), 101);
        assert!(is_screen_art(&playing));
        assert!(!playing.contains("private-key"));
        assert_ne!(loading, playing);
        assert_eq!(playing, screen_art(view::View(&playing_view), 109));
        assert_ne!(playing, screen_art(view::View(&playing_view), 110));
        state["current"] = json!("second");
        assert_ne!(
            playing,
            screen_art(view::View(&Snapshot::from_json(state)), 101)
        );
        assert!(!is_screen_art("image://lineup-screen/../../file/"));
        assert!(!is_screen_art(
            "image://lineup-screen/0123456789abcdef/more/"
        ));
    }

    #[test]
    fn null_id_requires_a_response_but_missing_id_is_a_notification() {
        let null = Call::parse(json!({"jsonrpc":"2.0","id":null,"method":"JSONRPC.Ping"})).unwrap();
        let missing = Call::parse(json!({"jsonrpc":"2.0","method":"JSONRPC.Ping"})).unwrap();
        assert_eq!(null.id, Some(Value::Null));
        assert_eq!(missing.id, None);
        assert_eq!(
            Call::parse(json!({"jsonrpc":"2.0","method":"JSONRPC.Ping","id":{}})).err(),
            Some(RpcError::Request)
        );
    }

    #[test]
    fn oversized_results_preserve_the_call_id_and_preceding_results() {
        let mut body = br#"[{"jsonrpc":"2.0","id":1,"result":"pong"},"#.to_vec();
        append_response(
            &mut body,
            json!({"jsonrpc":"2.0","id":"large","result":"x".repeat(256)}),
            100,
        );
        body.push(b']');
        let response: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(response[0]["result"], "pong");
        assert_eq!(response[1]["id"], "large");
        assert_eq!(response[1]["error"]["code"], -32001);
    }
