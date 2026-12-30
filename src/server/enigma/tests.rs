    use super::*;

    #[test]
    fn references_zap_the_correct_list_when_saved_playlist_is_active() {
        let clip = || json!({"key":"same","title":"Public"});
        let state = Snapshot::from_json(json!({"active_playlist":"saved-a","queue":[clip()],
            "playlists":[{"key":"initial","name":"Queue","items":[clip()]},
                         {"key":"saved-a","name":"Saved A","items":[clip()]},
                         {"key":"other","name":"Other","items":[clip()]}]}));
        for list in ["initial", "saved-a", "other"] {
            let playlist = playlists(&state).find(|p| p.key == list).unwrap();
            let bouquet = Bouquet::Clips(playlist).service(&state);
            let b = services_in(&state, &bouquet.reference).unwrap();
            let reference = b.services(&state).next().unwrap().reference;
            assert_eq!(
                playback_target(&state, &reference, "now", true).unwrap(),
                json!({"op":"playlist_play","playlist":list,"key":"same"})
            );
        }
        assert!(playback_target(&state, &service_ref("unknown", "same"), "now", true).is_err());
    }

    #[tokio::test]
    async fn native_bouquets_discover_and_zap_shortcuts_without_replacing_clip_services() {
        use std::{net::SocketAddr, sync::Arc, time::Duration};

        use tokio::{
            net::TcpListener,
            sync::{mpsc, watch},
        };

        use crate::server::{Activity, AllowedHosts, KodiListeners, router};

        let mut state = json!({
            "active_playlist":"active", "current":"now", "playback_active":true,
            "player":{"status":"playing","position":45,"duration":90}, "tv":{"power":"on"},
            "queue":[{"key":"other","title":"Other clip"},{"key":"now","title":"Current clip","duration":90}],
            "playback":{"active":{"current":"other"},"later":{"current":"remembered"}},
            "playlists":[
                {"key":"initial","name":"Queue","items":[{"key":"queued","title":"Queued clip"}]},
                {"key":"active","name":"A & B","items":[
                    {"key":"other","title":"Other clip"},{"key":"now","title":"Current clip","duration":90}
                ]},
                {"key":"later","name":"Later","items":[
                    {"key":"photo","provider":"immich","title":"Private asset","thumbnail":"/api/photos/image/private"},
                    {"key":"first","title":"First clip","url":"https://private.example/playback"},
                    {"key":"deleted","title":"Removed clip","status":"deleted"},
                    {"key":"remembered","title":"Saved clip"}
                ]},
                {"key":"empty","name":"Empty","items":[]},
                {"key":"local-only","name":"Local list","items":[{"key":"local","local":true,"title":"/private/media.mov"}]},
                {"key":"name-collision","name":"Playlist shortcuts","items":[]},
                {"key":"suffix-collision","name":"Playlist shortcuts (LineUp)","items":[]}
            ]
        });
        let (snapshots, rx) = watch::channel(Arc::new(Snapshot::from_json(state.clone())));
        let (tx, mut commands) = mpsc::channel(1);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hosts = AllowedHosts::new(listener.local_addr().unwrap(), None).unwrap();
        let origin = hosts.base_url();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                router(
                    hosts,
                    tx,
                    rx,
                    mpsc::channel(1).0,
                    Activity::default(),
                    Arc::default(),
                    crate::immich::Photos::default(),
                    KodiListeners::default(),
                )
                .0
                .into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        let get = |path| http.get(format!("{origin}{path}"));
        let read = |request: reqwest::RequestBuilder| async move {
            request
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        };

        let about = read(get("/api/about")).await;
        assert_eq!(about["info"]["ifaces"], json!([{"mac":null}]));
        assert_eq!(about["info"]["model"], "LineUp");
        assert_eq!(about["info"]["brand"], "LineUp");

        // openwebifpy 4.3.1 loads TV and radio bouquet pairs, then maps each
        // selected bouquet's epgnow sname to sref for zap.
        let tv = read(get("/api/bouquets").query(&[("stype", "tv")])).await;
        let radio = read(get("/api/bouquets").query(&[("stype", "radio")])).await;
        assert_eq!(radio["bouquets"], json!([]));
        assert_eq!(tv["bouquets"][0][1], "Queue");
        assert_eq!(tv["bouquets"][1][1], "Playlist shortcuts (LineUp 2)");
        assert_eq!(tv["bouquets"][6][1], "Playlist shortcuts");
        let queue_bref = tv["bouquets"][0][0].as_str().unwrap();
        let shortcuts_bref = tv["bouquets"][1][0].as_str().unwrap();
        let later_bref = tv["bouquets"][3][0].as_str().unwrap();

        let sources = read(get("/api/epgnow").query(&[("bRef", shortcuts_bref)])).await;
        let sources = sources["events"].as_array().unwrap();
        let names = |value: &Value| value["sname"].as_str().unwrap().to_owned();
        assert_eq!(
            sources.iter().map(names).collect::<Vec<_>>(),
            ["Queue", "A & B", "Later"]
        );
        let queue = sources[0]["sref"].as_str().unwrap();
        let active = sources[1]["sref"].as_str().unwrap();
        let later = sources[2]["sref"].as_str().unwrap();
        assert_eq!(
            later,
            "4097:0:1:0:0:0:0:0:0:0:lineup%3a//playlist/saved-later"
        );

        let default = read(get("/api/epgnow").query(&[("bRef", queue_bref)])).await;
        assert_eq!(default["events"][0]["sname"], "Queued clip");
        let recursive = read(get("/api/getallservices")).await;
        assert_eq!(
            recursive["services"][1]["subservices"][2]["servicereference"],
            later
        );
        let clips = read(get("/api/getservices").query(&[("sRef", later_bref)])).await;
        assert_eq!(
            clips["services"],
            json!([
                {"servicename":"First clip","servicereference":service_ref("later","first")},
                {"servicename":"Saved clip","servicereference":service_ref("later","remembered")}
            ])
        );
        let clip = clips["services"][0]["servicereference"].as_str().unwrap();

        let body = get("/web/epgnow")
            .query(&[("bRef", shortcuts_bref)])
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let xml = roxmltree::Document::parse(&body).unwrap();
        assert!(xml.root_element().has_tag_name("e2eventlist"));
        assert!(xml.descendants().any(|node| node.has_tag_name("e2eventservicename") && node.text() == Some("A & B")));
        assert!(
            xml.descendants()
                .any(|node| node.has_tag_name("e2eventservicereference")
                    && node.text() == Some(later))
        );

        let status = read(get("/api/statusinfo")).await;
        assert_eq!(status["currservice_station"], "Current clip");
        assert_eq!(
            status["currservice_serviceref"],
            service_ref("active", "now")
        );
        assert_eq!(status["position"], 45.0);
        assert_eq!(status["inStandby"], "false");

        for (path, reference, playlist, key) in [
            ("/api/zap", active, "active", "now"),
            ("/api/zap", later, "later", "remembered"),
            ("/api/zap", queue, "initial", "queued"),
            ("/web/zap", clip, "later", "first"),
        ] {
            let (response, ()) = tokio::join!(
                get(path).query(&[("sRef", reference)]).send(),
                async {
                    let (command, reply) =
                        tokio::time::timeout(Duration::from_secs(2), commands.recv())
                            .await
                            .unwrap()
                            .unwrap();
                    assert_eq!(
                        command,
                        crate::controller::Request::Command(
                            json!({"op":"playlist_play","playlist":playlist,"key":key,"_client":"Enigma2"})
                        )
                    );
                    reply.send(Ok(json!({}))).unwrap();
                }
            );
            let response = response.unwrap().error_for_status().unwrap();
            if path.starts_with("/web/") {
                assert!(
                    response
                        .text()
                        .await
                        .unwrap()
                        .contains("<e2state>True</e2state>")
                );
            } else {
                assert_eq!(response.json::<Value>().await.unwrap()["result"], true);
            }
        }

        // A stored shortcut points to the list, not the previously advertised
        // order or cursor. A private stored cursor falls back to a public clip.
        state["playlists"][0]["items"] = json!([]);
        state["playlists"][0]["name"] = json!("Renamed");
        state["playback"]["later"]["current"] = json!("photo");
        snapshots.send_replace(Arc::new(Snapshot::from_json(state.clone())));
        let (response, ()) = tokio::join!(read(get("/api/zap").query(&[("sRef", later)])), async {
            let (command, reply) = tokio::time::timeout(Duration::from_secs(2), commands.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                command,
                crate::controller::Request::Command(
                    json!({"op":"playlist_play","playlist":"later","key":"first","_client":"Enigma2"})
                )
            );
            reply.send(Ok(json!({}))).unwrap();
        });
        assert_eq!(response["result"], true);
        let tv = read(get("/api/bouquets").query(&[("stype", "tv")])).await;
        assert_eq!(tv["bouquets"][0][0], shortcuts_bref);
        assert_eq!(tv["bouquets"][1], json!([queue_bref, "Renamed"]));

        state["playlists"].as_array_mut().unwrap().remove(2);
        snapshots.send_replace(Arc::new(Snapshot::from_json(state)));
        let forged = service_ref("local-only", "local");
        let bad_reference = format!("{SERVICE_PREFIX}playlist/saved-%2Fetc%2Fpasswd");
        let old_queue = format!("{SERVICE_PREFIX}queue/now");
        for reference in [queue, later, clip, &forged, &bad_reference, &old_queue] {
            let ack = read(get("/api/zap").query(&[("sRef", reference)])).await;
            assert_eq!(ack["result"], false);
        }
        let stale = read(get("/api/epgnow").query(&[("bRef", later_bref)])).await;
        assert_eq!(stale["events"], json!([]));
        assert!(commands.try_recv().is_err());
        server.abort();
    }

    #[test]
    fn an_iptv_reference_unwraps_only_a_validated_youtube_link() {
        let state = Snapshot::default();
        let input = "4097:0:1:0:0:0:0:0:0:0:https%3a//www.youtube.com/watch?v=abcdefghijk&t=42:Friendly name";
        assert_eq!(
            playback_target(&state, input, "now", true).unwrap(),
            json!({"op":"add","url":"https://www.youtube.com/watch?v=abcdefghijk&t=42","playlist":false,"target":"now"})
        );
        assert_eq!(
            decode_reference_path("https%3A//youtu.be/abcdefghijk?q=a+b%2520").as_deref(),
            Some("https://youtu.be/abcdefghijk?q=a+b%20"),
        );
        let playlist =
            "5002:0:1:0:0:0:0:0:0:0:plugin%3a//plugin.video.youtube/play/?playlist_id=PLabcdefghij";
        assert_eq!(
            playback_target(&state, playlist, "queue", true).unwrap(),
            json!({"op":"add","url":"https://www.youtube.com/playlist?list=PLabcdefghij","playlist":true,"target":"queue"})
        );
        for bad in [
            "4097:0:1:0:0:0:0:0:0:0:file%3a///etc/passwd:Local",
            "4097:0:1:0:0:0:0:0:0:0:https%3a//www.youtube.com@127.0.0.1/watch?v=abcdefghijk",
            "4097:0:1:0:0:0:0:0:0:0:https%3a//youtu.be/abcdefghijk%00",
            "4097:0:1:0:0:0:0:0:0:0:%FF",
        ] {
            assert!(
                playback_target(&state, bad, "now", true).is_err(),
                "accepted {bad}"
            );
        }
    }

    #[test]
    fn private_and_local_entries_do_not_have_remote_service_references() {
        let state = Snapshot::from_json(
            json!({"active_playlist":"main","playlists":[{"key":"main","name":"Main","items":[]}],
            "queue":[{"key":"local","local":true,"title":"private.mov"},
            {"key":"photo","provider":"immich","title":"Photo"}],"playback_active":true,"current":"photo"}),
        );
        assert!(current_service(&state).is_none());
        assert!(channels("main", items(&state["queue"])).next().is_none());
        assert!(playback_target(&state, &service_ref("main", "local"), "now", true).is_err());
        assert!(playback_target(&state, &service_ref("main", "photo"), "now", true).is_err());
    }

    #[test]
    fn xml_metadata_cannot_insert_elements_or_invalid_code_points() {
        let mut xml = Xml(String::new());
        xml.text("e2servicename", "a </e2servicename> & \"'📺\0\u{ffff}");
        assert_eq!(
            xml.0,
            "<e2servicename>a &lt;/e2servicename&gt; &amp; &quot;&apos;📺��</e2servicename>"
        );
    }

    #[test]
    fn rewind_targets_the_selected_clip_and_clamps_at_zero() {
        let state = Snapshot::from_json(
            json!({"current":"clip","queue":[{"key":"clip"}],"player":{"position":3}}),
        );
        let args = Args {
            command: Some("168".into()),
            ..Args::default()
        };
        assert_eq!(
            remote_button(&state, &args).unwrap(),
            json!({"op":"seek","position":0.0,"key":"clip"})
        );
    }

    #[tokio::test]
    async fn power_routes_only_control_tv_and_report_native_standby_state() {
        use std::{net::SocketAddr, sync::Arc, time::Duration};

        use tokio::{
            net::TcpListener,
            sync::{mpsc, watch},
        };

        use crate::server::{Activity, AllowedHosts, KodiListeners, router};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hosts = AllowedHosts::new(listener.local_addr().unwrap(), None).unwrap();
        let origin = hosts.base_url();
        let (tx, mut commands) = mpsc::channel(1);
        let snapshot = |power, error: Option<&str>| {
            Arc::new(Snapshot::from_json(
                json!({"tv":{"power":power,"power_error":error}}),
            ))
        };
        let (snapshots, rx) = watch::channel(snapshot("on", None));
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                router(
                    hosts,
                    tx,
                    rx,
                    mpsc::channel(1).0,
                    Activity::default(),
                    Arc::default(),
                    crate::immich::Photos::default(),
                    KodiListeners::default(),
                )
                .0
                .into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        let url = |path| format!("{origin}{path}");
        for (power, standby, error) in [
            ("on", false, None),
            ("sleeping", true, None),
            ("standby", true, None),
            ("waking", false, None),
            ("unavailable", false, Some("CEC <unavailable>")),
        ] {
            snapshots.send_replace(snapshot(power, error));
            let read = http.get(url("/api/powerstate")).send().await.unwrap();
            let status = http.get(url("/api/statusinfo")).send().await.unwrap();
            let read: Value = read.json().await.unwrap();
            let status: Value = status.json().await.unwrap();
            assert_eq!(read["result"], power != "unavailable");
            assert_eq!(read["instandby"], standby);
            assert_eq!(status["inStandby"], standby.to_string());
            for value in [read, status] {
                assert_eq!(value["power"], power);
                assert_eq!(value["power_error"], json!(error));
            }
            for (endpoint, tag) in [
                ("powerstate?newstate=-1", "e2powerstate"),
                ("statusinfo", "e2statusinfo"),
            ] {
                let body = http
                    .get(format!("{origin}/web/{endpoint}"))
                    .send()
                    .await
                    .unwrap()
                    .text()
                    .await
                    .unwrap();
                let xml = roxmltree::Document::parse(&body).unwrap();
                let root = xml.root_element();
                assert!(root.has_tag_name(tag));
                let field = |tag| {
                    root.children()
                        .find(|node| node.has_tag_name(tag))
                        .and_then(|node| node.text())
                };
                assert_eq!(
                    field("e2instandby"),
                    Some(if standby { "true" } else { "false" })
                );
                assert_eq!(field("e2power"), Some(power));
                assert_eq!(field("e2powererror"), error);
            }
        }

        let unavailable = http
            .get(url("/api/powerstate?newstate=4"))
            .send()
            .await
            .unwrap();
        assert_eq!(unavailable.json::<Value>().await.unwrap()["result"], false);
        snapshots.send_replace(snapshot("on", None));
        for value in ["1", "2", "3", "6", "reboot"] {
            let refused = http
                .get(format!("{origin}/api/powerstate?newstate={value}"))
                .send()
                .await
                .unwrap();
            assert_eq!(refused.json::<Value>().await.unwrap()["result"], false);
        }
        let cross_site = http
            .get(url("/api/powerstate?newstate=5"))
            .header("sec-fetch-site", "cross-site")
            .send()
            .await
            .unwrap();
        assert_eq!(cross_site.status(), StatusCode::FORBIDDEN);
        for path in [
            "/api/powerstate?newstate=5",
            "/web/powerstate?newstate=0",
            "/api/remotecontrol?command=116",
        ] {
            assert_eq!(
                http.head(url(path)).send().await.unwrap().status(),
                StatusCode::METHOD_NOT_ALLOWED
            );
        }
        assert_eq!(
            http.head(url("/web/powerstate"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        let long = http
            .get(url("/api/remotecontrol?command=116&type=long"))
            .send()
            .await
            .unwrap();
        assert_eq!(long.json::<Value>().await.unwrap()["result"], false);
        assert!(commands.try_recv().is_err());

        for (path, before, target, power, success) in [
            (
                "/api/powerstate?newstate=5",
                "on",
                "standby",
                "sleeping",
                true,
            ),
            (
                "/api/remotecontrol?command=116",
                "standby",
                "wake",
                "waking",
                true,
            ),
            (
                "/api/powerstate?newstate=0",
                "on",
                "standby",
                "sleeping",
                true,
            ),
            (
                "/api/powerstate?newstate=0",
                "standby",
                "wake",
                "waking",
                true,
            ),
            (
                "/api/remotecontrol?command=82",
                "on",
                "standby",
                "sleeping",
                true,
            ),
            (
                "/web/powerstate?newstate=4",
                "standby",
                "wake",
                "waking",
                true,
            ),
            (
                "/api/powerstate?newstate=4",
                "standby",
                "wake",
                "standby",
                false,
            ),
        ] {
            snapshots.send_replace(snapshot(before, None));
            let (response, ()) = tokio::join!(http.get(url(path)).send(), async {
                let (command, reply) =
                    tokio::time::timeout(Duration::from_secs(2), commands.recv())
                        .await
                        .unwrap()
                        .unwrap();
                assert_eq!(
                    command,
                    crate::controller::Request::Command(
                        json!({"op":"tv_power","action":target,"_client":"Enigma2"})
                    )
                );
                snapshots.send_replace(snapshot(power, None));
                let result = if success {
                    Ok(json!({}))
                } else {
                    Err(anyhow::anyhow!("private diagnostic"))
                };
                reply.send(result).unwrap();
            });
            let response = response.unwrap().error_for_status().unwrap();
            if path.starts_with("/web/") {
                let body = response.text().await.unwrap();
                assert!(body.contains("<e2instandby>false</e2instandby>"));
                assert!(body.contains("<e2result>True</e2result>"));
                continue;
            }
            let body: Value = response.json().await.unwrap();
            assert_eq!(body["result"], success);
            if path.starts_with("/api/powerstate") {
                assert_eq!(body["power"], power);
                assert_eq!(body["instandby"], target == "standby" || !success);
            }
            if !success {
                assert_eq!(body["message"], "TV power command failed");
            }
        }
        server.abort();
    }

    #[test]
    fn track_selectors_are_indices_scoped_to_the_current_catalog() {
        let state = Snapshot::from_json(
            json!({"current":"clip","queue":[{"key":"clip"}],"playback_active":true,
            "tracks":{"video":true,"audio":[{"id":"audio_explicit","label":"French"}],
                "subtitles":[{"id":"sub_manual_en","label":"English","url":"https://private"}]}}),
        );
        assert_eq!(
            select_track(&state, TrackKind::Audio, "0").unwrap(),
            json!({"op":"audio_track","key":"clip","id":""})
        );
        assert_eq!(
            select_track(&state, TrackKind::Audio, "1").unwrap()["id"],
            "audio_explicit"
        );
        assert_eq!(
            select_track(&state, TrackKind::Subtitle, "0").unwrap()["id"],
            "sub_manual_en"
        );
        assert_eq!(
            select_track(&state, TrackKind::Subtitle, "-1").unwrap()["id"],
            ""
        );
        assert!(select_track(&state, TrackKind::Subtitle, "1").is_err());
    }
