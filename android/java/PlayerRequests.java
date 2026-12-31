package org.lineup.tv;

import java.util.HashMap;
import java.util.function.Consumer;
import org.json.JSONObject;
import static org.lineup.tv.Bridge.object;

/** Main-thread endpoint for requests whose response is not a queue mutation. */
final class PlayerRequests {
    private final Bridge bridge;
    private final HashMap<Long, Consumer<JSONObject>> resolving = new HashMap<>();
    private long nextToken;

    PlayerRequests(Bridge bridge) { this.bridge = bridge; }

    Runnable external(JSONObject item, Consumer<JSONObject> done) {
        long token = ++nextToken;
        if (!bridge.submit(object("op", "resolve_external", "item", item, "token", token))) {
            done.accept(object("error", "Player busy"));
            return () -> {};
        }
        resolving.put(token, done);
        return () -> {
            resolving.remove(token);
            bridge.submit(object("op", "cancel_external", "token", token));
        };
    }

    void resolved(JSONObject request) {
        Consumer<JSONObject> done = resolving.remove(request.optLong("token"));
        if (done != null) done.accept(request.optJSONObject("result"));
    }

    void handle(JSONObject request, PlayerService service, Engine engine, Overlay overlay, JSONObject plan) {
        JSONObject command = request.optJSONObject("command");
        long token = request.optLong("token");
        Consumer<JSONObject> reply = result -> bridge.submit(object("op", "rpc_response", "token", token, "result", result));
        switch (command.optString("op")) {
            case "preview":
                service.resolver().preview(command.optString("id"), command.optBoolean("list"), reply);
                return;
            case "prime": service.prime(); break;
            case "preload":
                service.preload(command.optJSONObject("item"), plan.optString("mode", "video"),
                        plan.optBoolean("prefer_sdr") ? Resolver.VideoRange.SDR : Resolver.VideoRange.AUTO);
                break;
            case "clear_cache":
                engine.playbackCache().clear(() -> reply.accept(new JSONObject()));
                return;
            case "cache_export":
                engine.playbackCache().export(command, reply);
                return;
            case "remote":
                JSONObject response = overlay == null ? object("error", "Open LineUp on the TV to use the remote")
                        : overlay.remote(command.optString("key"));
                JSONObject action = response.optJSONObject("resolved_action");
                if (action != null) service.checkpointStep(action);
                reply.accept(response);
                return;
            default:
                reply.accept(object("error", "Unknown command"));
                return;
        }
        reply.accept(new JSONObject());
    }

}
