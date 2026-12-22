local mp = require 'mp'

-- keep-open=always guards normal EOF, but a fatal error can advance the
-- playlist. Remove any speculative successor while the core is still in
-- its unload hook. An explicit loadfile replace has only one entry left.
mp.add_hook('on_unload', 50, function()
    if mp.get_property_number('playlist-count', 0) > 1 then
        mp.commandv('playlist-clear')
    end
end)
mp.set_property_native('user-data/lineup-prefetch-guard', true)
