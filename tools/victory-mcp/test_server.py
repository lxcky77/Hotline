# SPDX-License-Identifier: GPL-3.0-or-later
"""Tests of victory-mcp's protocol and checks, with fakes for the rig and
the control port: nothing is launched, stopped or connected to."""

import json
import os
import socket
import sys
import tempfile
import threading
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import server  # noqa: E402


def rpc(method, params=None, id=1):
    m = {"jsonrpc": "2.0", "method": method}
    if id is not None:
        m["id"] = id
    if params is not None:
        m["params"] = params
    line = server.handle_line(json.dumps(m))
    return json.loads(line) if line else None


class Protocol(unittest.TestCase):
    def test_initialize_and_list(self):
        r = rpc("initialize", {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "t"}})
        self.assertEqual(r["result"]["protocolVersion"], "2025-03-26")
        self.assertIn("tools", r["result"]["capabilities"])
        self.assertEqual(r["result"]["serverInfo"]["name"], "victory")
        self.assertIsNone(rpc("notifications/initialized", id=None))
        names = [t["name"] for t in rpc("tools/list")["result"]["tools"]]
        self.assertEqual(names, ["session_status", "launch_session", "stop_session", "get_stats", "list_switches",
                                 "list_registry", "set_switch", "set_time", "set_time_scale", "get_log_tail", "press_keys", "capture_frames", "screenshot", "read_memory",
                                 "scan_memory", "write_memory", "get_position", "get_camera", "set_camera", "teleport"])
        for t in rpc("tools/list")["result"]["tools"]:
            self.assertEqual(t["inputSchema"]["type"], "object")
        self.assertEqual(rpc("ping")["result"], {})

    def test_capture_frames_checks_before_asking(self):
        for bad in ({"count": 0}, {"count": 17}, {"every": 9}, {"count": True}, {"crop": {"x": 0}},
                    {"crop": {"x": 0, "y": 0, "w": 0, "h": 5}}):
            with self.assertRaises(ValueError, msg=str(bad)):
                server.t_capture_frames(bad)

    def test_set_switch_names_the_values_beyond_the_choices(self):
        # These switches take values their listed choices do not show.
        tools = {t["name"]: t for t in rpc("tools/list")["result"]["tools"]}
        text = tools["set_switch"]["description"]
        for form in ("constant:<level>", "grey:<level>", "hh:mm", "0.1 to 2.0", "shader hashes"):
            self.assertIn(form, text)
        self.assertNotIn("to one of its choices", text)

    def test_screenshot_warns_it_copies_the_screen(self):
        tools = {t["name"]: t for t in rpc("tools/list")["result"]["tools"]}
        self.assertIn("SCREEN", tools["screenshot"]["description"])
        self.assertIn("capture_frames", tools)

    def test_errors(self):
        self.assertEqual(json.loads(server.handle_line("{nope"))["error"]["code"], -32700)
        self.assertEqual(json.loads(server.handle_line('{"id":1,"method":"x"}'))["error"]["code"], -32600)
        self.assertEqual(rpc("tools/unknown")["error"]["code"], -32601)
        self.assertEqual(rpc("tools/call", {"name": "rm_rf"})["error"]["code"], -32602)
        self.assertEqual(server.handle_line("   "), "")
        # A notification that fails gets no reply.
        self.assertIsNone(rpc("bogus", id=None))

    def test_tool_errors_are_results(self):
        r = rpc("tools/call", {"name": "set_switch", "arguments": {"name": "late_wait_lists"}})["result"]
        self.assertTrue(r["isError"])
        r = rpc("tools/call", {"name": "launch_session", "arguments": {"launcher": "..\\evil.cmd"}})["result"]
        self.assertTrue(r["isError"])
        self.assertIn("Play-*.cmd", r["content"][0]["text"])


class Checks(unittest.TestCase):
    def test_launcher_names(self):
        with tempfile.TemporaryDirectory() as d:
            old = server.PLAY
            server.PLAY = d
            try:
                open(os.path.join(d, "Play-mod1.cmd"), "w").close()
                self.assertTrue(server.check_launcher("Play-mod1.cmd").endswith("Play-mod1.cmd"))
                for bad in ["Play-none.cmd", "evil.cmd", "Play-mod1.bat", "..\\Play-mod1.cmd", "Play-../x.cmd",
                            "C:\\Play-mod1.cmd", "Play-mod1.cmd & calc", None, 3]:
                    with self.assertRaises(ValueError, msg=repr(bad)):
                        server.check_launcher(bad)
            finally:
                server.PLAY = old

    def test_launcher_args(self):
        self.assertEqual(server.check_args(None), ["x"])
        self.assertEqual(server.check_args(["x", "-", "30"]), ["x", "-", "30"])
        self.assertEqual(server.check_args("x rt"), ["x", "rt"])
        for bad in [["x&calc"], ["a", "b", "c", "d"], [3], ["toolongword"]]:
            with self.assertRaises(ValueError):
                server.check_args(bad)

    def test_launch_is_refused_while_a_game_runs(self):
        with tempfile.TemporaryDirectory() as d:
            old = (server.PLAY, server.games, server.spawn)
            server.PLAY = d
            open(os.path.join(d, "Play-mod1.cmd"), "w").close()
            started = []
            server.games = lambda: [("victory-mem11-run.exe", 42)]
            server.spawn = lambda argv, cwd: started.append(argv)
            try:
                with self.assertRaises(ValueError):
                    server.t_launch_session({"launcher": "Play-mod1.cmd"})
                self.assertEqual(started, [])
                server.games = lambda: []
                server.STOP, old_stop = os.path.join(d, "STOP-RUN"), server.STOP
                open(server.STOP, "w").close()
                r = server.t_launch_session({"launcher": "Play-mod1.cmd"})
                self.assertEqual(r["args"], ["x"])
                self.assertEqual(started[0][:2], ["cmd.exe", "/c"])
                self.assertFalse(os.path.exists(server.STOP), "a stale STOP-RUN is removed")
                server.STOP = old_stop
            finally:
                server.PLAY, server.games, server.spawn = old

    def test_stop_leaves_no_stop_run(self):
        with tempfile.TemporaryDirectory() as d:
            old = (server.STOP, server.games)
            server.STOP = os.path.join(d, "STOP-RUN")
            calls = iter([[("victory-mod1-run.exe", 7)], [], [], []])
            server.games = lambda: next(calls, [])
            try:
                r = server.t_stop_session({})
                self.assertTrue(r["stopped"])
                self.assertFalse(os.path.exists(server.STOP))
                server.games = lambda: []
                open(server.STOP, "w").close()
                self.assertFalse(server.t_stop_session({})["stopped"])
                self.assertFalse(os.path.exists(server.STOP))
            finally:
                server.STOP, server.games = old

    def test_game_names(self):
        for name in ["victory.exe", "victory-mod1-run.exe", "Victory-native-run.exe"]:
            self.assertTrue(server.GAME.match(name), name)
        for name in ["victory_gpu-1234.exe", "notvictory.exe", "victory.exe.bak"]:
            self.assertFalse(server.GAME.match(name), name)

    def test_tail(self):
        with tempfile.TemporaryDirectory() as d:
            p = os.path.join(d, "victory.log")
            with open(p, "w", encoding="utf-8") as f:
                for i in range(30):
                    f.write(f"line {i} {'fps' if i % 5 == 0 else 'x'}\n")
            self.assertEqual(server.tail(p, 2), ["line 28 x", "line 29 x"])
            self.assertEqual(server.tail(p, 2, "fps"), ["line 20 fps", "line 25 fps"])


class Memory(unittest.TestCase):
    """The memory tools' checks and requests, with the port faked."""

    def setUp(self):
        self.sent = []
        self.old = server.control

        def fake(cmd, timeout=10.0, **args):
            self.sent.append((cmd, args, timeout))
            if cmd == "read_memory":
                return {"addr": "0x1000", "hex": "0e000000ffffffff0000c041????????"}
            return {"ok": True}
        server.control = fake

    def tearDown(self):
        server.control = self.old

    def test_addresses(self):
        for good in ["0x7ff612340000", "image+0x1234", "image+ff", " 0x10 "]:
            server.check_address(good)
        for bad in ["1234", "0x", "image+", "image-0x10", "0x12345678901234567", "C:\\x", 4096, None]:
            with self.assertRaises(ValueError, msg=repr(bad)):
                server.check_address(bad)

    def test_read_decodes(self):
        r = server.t_read_memory({"addr": "image+0x10", "len": 16, "type": "u32"})
        self.assertEqual(r["values"], [14, 0xFFFFFFFF, 0x41C00000, None])
        r = server.t_read_memory({"addr": "image+0x10", "len": 16, "type": "f32"})
        self.assertEqual(r["values"][2], 24.0)
        self.assertEqual(server.decode("0eff", "u8"), [14, 255])
        self.assertEqual(server.decode("ffffffff", "i32"), [-1])
        self.assertEqual(self.sent[0][:2], ("read_memory", {"addr": "image+0x10", "len": 16}))
        for bad in [{"addr": "image+0x10", "len": 65537}, {"addr": "image+0x10", "len": 0}, {"addr": "x"},
                    {"addr": "0x10", "type": "f64"}]:
            with self.assertRaises(ValueError, msg=repr(bad)):
                server.t_read_memory(bad)

    def test_scan_requests(self):
        server.t_scan_memory({"value": 14})
        self.assertEqual(self.sent[-1][:2], ("scan_memory", {"value": 14, "type": "u32"}))
        self.assertGreaterEqual(self.sent[-1][2], 60, "scans get a long timeout")
        server.t_scan_memory({"value": 1.5, "type": "f32", "start": "0x1000", "end": "0x2000", "max": 1000,
                              "tolerance": 0.01})
        self.assertEqual(self.sent[-1][1], {"value": 1.5, "type": "f32", "start": "0x1000", "end": "0x2000",
                                            "max": 1000, "tolerance": 0.01})
        server.t_scan_memory({"filter": "changed"})
        self.assertEqual(self.sent[-1][1], {"filter": "changed"})
        server.t_scan_memory({"filter": "equals", "value": 15})
        self.assertEqual(self.sent[-1][1], {"filter": "equals", "value": 15})
        for bad in [{}, {"value": "14"}, {"value": True}, {"value": 1, "type": "u64"}, {"value": 1, "start": "0x10"},
                    {"filter": "bigger"}, {"filter": "equals"}, {"filter": "changed", "start": "0x1", "end": "0x2"},
                    {"value": 1, "max": 5000}]:
            with self.assertRaises(ValueError, msg=repr(bad)):
                server.t_scan_memory(bad)

    def test_write_requests(self):
        server.t_write_memory({"addr": "image+0x10", "hex": "0e 00 00 00"})
        self.assertEqual(self.sent[-1][:2], ("write_memory", {"addr": "image+0x10", "hex": "0e 00 00 00"}))
        server.t_write_memory({"addr": "image+0x10", "value": 6, "type": "u8"})
        self.assertEqual(self.sent[-1][1], {"addr": "image+0x10", "value": 6, "type": "u8"})
        for bad in [{"addr": "image+0x10"}, {"addr": "image+0x10", "hex": "0e0"}, {"addr": "image+0x10", "hex": "zz"},
                    {"addr": "image+0x10", "hex": "00" * 257}, {"addr": "nowhere", "hex": "00"}]:
            with self.assertRaises(ValueError, msg=repr(bad)):
                server.t_write_memory(bad)

    def test_time_requests(self):
        server.t_set_time({"hour": 22})
        self.assertEqual(self.sent[-1][:2], ("set_switch", {"name": "time_of_day", "value": "22"}))
        server.t_set_time({"hour": 5, "minute": 7})
        self.assertEqual(self.sent[-1][1], {"name": "time_of_day", "value": "5:07"})
        server.t_set_time_scale({"scale": 0.3})
        self.assertEqual(self.sent[-1][1], {"name": "time_scale", "value": "0.3"})
        server.t_set_time_scale({"scale": 1})
        self.assertEqual(self.sent[-1][1], {"name": "time_scale", "value": "1.0"})
        for bad in [{}, {"hour": 24}, {"hour": -1}, {"hour": "22"}, {"hour": True}, {"hour": 1, "minute": 60}]:
            with self.assertRaises(ValueError, msg=repr(bad)):
                server.t_set_time(bad)
        for bad in [{}, {"scale": 0.05}, {"scale": 2.5}, {"scale": "1"}]:
            with self.assertRaises(ValueError, msg=repr(bad)):
                server.t_set_time_scale(bad)

    def test_errors_are_tool_errors(self):
        r = rpc("tools/call", {"name": "write_memory", "arguments": {"addr": "x", "hex": "00"}})["result"]
        self.assertTrue(r["isError"])
        self.assertEqual(self.sent, [])


class FakePort(unittest.TestCase):
    """The control client against a fake port speaking the emulator's lines."""

    def test_control_round_trip(self):
        listener = socket.socket()
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        port = listener.getsockname()[1]
        seen = []

        def serve():
            conn, _ = listener.accept()
            with conn:
                data = b""
                while not data.endswith(b"\n"):
                    data += conn.recv(4096)
                req = json.loads(data)
                seen.append(req)
                if req["cmd"] == "set_switch":
                    conn.sendall(b'{"id":1,"ok":false,"error":"late_wait_lists: \\"x\\" is not a number"}\n')
                else:
                    conn.sendall(b'{"id":1,"ok":true,"result":{"fps":19.8,"path":"C:\\\\run\\\\shot.png"}}\n')

        for cmd, ok in [("get_stats", True), ("set_switch", False)]:
            t = threading.Thread(target=serve)
            t.start()
            os.environ["VICTORY_CONTROL_PORT"] = str(port)
            try:
                if ok:
                    self.assertEqual(server.control(cmd)["fps"], 19.8)
                else:
                    with self.assertRaises(server.ControlError) as e:
                        server.control(cmd, name="late_wait_lists", value="x")
                    self.assertIn("not a number", str(e.exception))
            finally:
                del os.environ["VICTORY_CONTROL_PORT"]
            t.join(5)
        listener.close()
        self.assertEqual(seen[0]["cmd"], "get_stats")
        self.assertEqual(seen[1], {"name": "late_wait_lists", "value": "x", "id": 1, "cmd": "set_switch"})

    def test_no_port_is_a_tool_error(self):
        os.environ["VICTORY_CONTROL_PORT"] = "1"  # out of range: the default, where nothing listens in tests
        try:
            s = socket.socket()
            s.bind(("127.0.0.1", 0))
            free = s.getsockname()[1]
            s.close()
            os.environ["VICTORY_CONTROL_PORT"] = str(free)
            r = rpc("tools/call", {"name": "get_stats", "arguments": {}})["result"]
            self.assertTrue(r["isError"])
            self.assertIn("no control port", r["content"][0]["text"])
        finally:
            del os.environ["VICTORY_CONTROL_PORT"]


class Spawn(unittest.TestCase):
    def test_launcher_output_reaches_its_redirect(self):
        # DETACHED_PROCESS (8) gives the game a console of its own, which
        # drops the launcher's ">> victory.log 2>&1": every MCP run's log was
        # 0 bytes.
        self.assertEqual(server.DETACHED & 0x8, 0)
        self.assertEqual(server.DETACHED & 0x08000000, 0x08000000)
        if os.name != "nt":
            return
        with tempfile.TemporaryDirectory() as d:
            out = os.path.join(d, "out.txt")
            script = os.path.join(d, "t.cmd")
            with open(script, "w") as f:
                f.write('@echo off\r\nwhere.exe no-such-program-here >> "%s" 2>&1\r\necho done> "%s.done"\r\n' % (out, out))
            server.spawn(["cmd.exe", "/c", script], d)
            for _ in range(100):
                if os.path.exists(out + ".done"):
                    break
                threading.Event().wait(0.1)
            self.assertGreater(os.path.getsize(out), 0)


if __name__ == "__main__":
    unittest.main()
