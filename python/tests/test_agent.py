import os
import sys
import threading
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "..", "src"))

from dialog_agent import Agent, AgentError  # noqa: E402

FAKE = [sys.executable, os.path.join(os.path.dirname(__file__), "..", "..", "testing", "fake_agent.py")]


def agent(password="correct horse", **kwargs):
    return Agent(binary=FAKE, password=password, number="1234 5678 9012 3456", server="http://127.0.0.1:1", data_dir="unused", **kwargs)


class AgentTest(unittest.TestCase):
    def test_ask_and_outcomes(self):
        with agent() as a:
            self.assertEqual(a.account["number"], "1234 5678 9012 3456")
            o = a.ask_and_wait("@ana", "Please approve")
            self.assertTrue(o.approved and o.answered)
            self.assertEqual(o.choice, "approve")
            self.assertFalse(a.ask_and_wait("@ana", "please deny").approved)
            o = a.ask_and_wait("@ana", "Which?", options=[("eu", "Europe"), "America"], allow_text=True)
            self.assertEqual((o.choice, o.text), ("eu", "because"))
            o = a.ask_and_wait("@ana", "this will expire", expires_in=1)
            self.assertEqual((o.state, o.approved, o.choice), ("expired", False, None))
            rid = a.ask("@ana", "stays open", approve="Pay", deny="No")
            self.assertEqual(a.wait(rid, timeout=0.1).state, "open")
            self.assertEqual(a.cancel(rid).state, "cancelled")
            self.assertEqual(a.outcome(rid).state, "cancelled")
            self.assertEqual(a.send("c1", "abc"), "m3")

    def test_errors_and_events(self):
        with agent() as a:
            with self.assertRaises(AgentError) as e:
                a.ask("@ana", "  ")
            self.assertEqual(e.exception.code, "invalid_input")
            with self.assertRaises(AgentError) as e:
                a.outcome("nothing")
            self.assertEqual(e.exception.code, "not_found")
            a.ask_and_wait("@ana", "approve")
            events = list(a.events(timeout=0.5))
            self.assertEqual([e["event"] for e in events], ["message", "answer"])
            self.assertEqual(events[0]["text"], "hello")
        with self.assertRaises(AgentError):
            a.me()

    def test_sessions(self):
        with agent() as a:
            message = next(a.events(timeout=5))
            self.assertEqual((message["session_id"], message["session_title"], message["session_new"]), ("s1", "Plan", True))
            self.assertEqual(a.send("c1", "abc", session_id="s1"), "m3@s1")
            self.assertEqual(a.send("c1", "abc"), "m3")
            rid = a.ask("c1", "approve", session_id="s1")
            self.assertTrue(rid.endswith("@s1"))
            self.assertTrue(a.wait(rid).approved)
            self.assertIsNone(a.set_session_title("c1", "s1", "Release plan"))
            with self.assertRaises(AgentError) as e:
                a.set_session_title("c1", "s9", "x")
            self.assertEqual(e.exception.code, "not_found")
            with self.assertRaises(AgentError) as e:
                a.set_session_title("c1", "s1", "  ")
            self.assertEqual(e.exception.code, "invalid_input")

    def test_profile(self):
        import tempfile
        with agent() as a:
            self.assertEqual(a.profile(), {"name": "Fake", "status": "", "photo": False})
            self.assertEqual(a.set_name("Helper")["name"], "Helper")
            self.assertEqual(a.set_status("Answers within a minute")["status"], "Answers within a minute")
            with tempfile.TemporaryDirectory() as d:
                png = os.path.join(d, "photo.png")
                with open(png, "wb") as f:
                    f.write(b"\x89PNG\r\n\x1a\nrest")
                # A relative path is made absolute before it reaches the program.
                cwd = os.getcwd()
                os.chdir(d)
                try:
                    self.assertTrue(a.set_photo("photo.png")["photo"])
                finally:
                    os.chdir(cwd)
                text = os.path.join(d, "notes.txt")
                with open(text, "w") as f:
                    f.write("not a picture")
                with self.assertRaises(AgentError) as e:
                    a.set_profile(name="Other", photo=text)
                self.assertEqual(e.exception.code, "invalid_input")
            self.assertEqual(a.profile(), {"name": "Helper", "status": "Answers within a minute", "photo": True}, "nothing changed")
            self.assertFalse(a.remove_photo()["photo"])
            self.assertTrue(a.set_photo(b"\xff\xd8\xff\xe0 jpeg")["photo"])
            for bad, code in ((dict(name=" "), "invalid_input"), (dict(status="x" * 141), "invalid_input"), (dict(photo="/no/such.png"), "not_found")):
                with self.assertRaises(AgentError) as e:
                    a.set_profile(**bad)
                self.assertEqual(e.exception.code, code)
            with self.assertRaises(AgentError) as e:
                a.set_profile(photo=b"x", remove_photo=True)
            self.assertEqual(e.exception.code, "invalid_input")
            self.assertEqual(a.set_profile(status="", remove_photo=True), {"name": "Helper", "status": "", "photo": False})
            self.assertEqual(a.clear_status()["status"], "")

    def test_open_line(self):
        with agent() as a:
            self.assertTrue(a.open_line, "on by default")
        with agent(open_line=False) as a:
            self.assertFalse(a.open_line)
        with agent(open_line=True) as a:
            self.assertTrue(a.open_line)

    def test_controlling_an_agent(self):
        with agent(allowed=["@ana"]) as a:
            self.assertEqual(a.allowed, ["u1"])
            events = list(a.events(timeout=0.5))
            self.assertEqual([(e["event"], e.get("from")) for e in events], [("message", "u1"), ("stop", "u1")], "nothing from Bob")
            self.assertEqual(events[0]["attachments"][0]["file_name"], "notes.txt")
            self.assertEqual(events[1]["session_id"], "s1")
            self.assertTrue(a.download("m0", "m0-0").endswith("notes.txt"))
            self.assertIsNone(a.working("c1", "Running npm test"))
            self.assertIsNone(a.idle("c1"))
            self.assertEqual(a.send_file("c1", FAKE[1], "the fake", session_id="s1"), "f-fake_agent.py@s1")
            with self.assertRaises(AgentError) as e:
                a.send_file("c1", "/no/such/file")
            self.assertEqual(e.exception.code, "not_found")
            self.assertIsNone(a.set_commands("c1", [("stop", "Stop the task"), {"command": "new", "description": "Start clean"}]))
            with self.assertRaises(AgentError):
                a.set_commands("c1", [("Bad Command", "")])
            o = a.ask_and_wait("c1", "always allow Bash?", always=True)
            self.assertTrue(o.approved and o.always)
            o = a.ask_and_wait("c1", "approve once")
            self.assertTrue(o.approved and not o.always)
        with agent(allowed=[]) as a:
            self.assertEqual([e.get("from") for e in a.events(timeout=0.5) if e["event"] == "message"], ["u1", "u2"], "empty: anyone")
        with self.assertRaises(AgentError) as e:
            agent(allowed=["@nobody"])
        self.assertEqual(e.exception.code, "not_found")

    def test_calls_do_not_wait_for_each_other(self):
        with agent() as a:
            slow = a.ask("@ana", "slow approve")
            got = []
            t = threading.Thread(target=lambda: got.append(a.wait(slow)))
            t.start()
            self.assertEqual(a.me()["number"], "1234 5678 9012 3456")
            t.join(5)
            self.assertTrue(got and got[0].approved)

    def test_voice_calls(self):
        os.environ["FAKE_AGENT_CALL"] = "1"
        try:
            with agent() as a:
                ringing = next(e for e in a.events(timeout=5) if e["event"] == "call")
                self.assertEqual((ringing["call_id"], ringing["from"], ringing["video"]), ("k1", "u1", False))
                with self.assertRaises(AgentError) as e:
                    a.answer_call("k1", sample_rate=44100)
                self.assertEqual(e.exception.code, "invalid_input")
                call = a.answer_call("k1", sample_rate=8000)
                self.assertEqual((call.call_id, call.sample_rate), ("k1", 8000))
                self.assertTrue(call.wait_connected(5) and call.connected)
                frame = bytes(range(64)) * 5
                self.assertEqual(call.write(frame), 20)
                self.assertEqual(call.read(timeout=5), frame, "the sound comes back as bytes")
                self.assertIsNone(call.read(timeout=0.05), "nothing more yet")
                self.assertIsNone(call.ended)
                self.assertEqual(call.queued_ms(), 20)
                call.clear()
                self.assertEqual(call.queued_ms(), 0)
                call.hang_up()
                self.assertIsNone(call.read(timeout=5), "over")
                self.assertEqual(call.ended, "hangup")
                self.assertFalse(call.connected)
                call.hang_up()
                with self.assertRaises(AgentError) as e:
                    call.write(frame)
                self.assertEqual(e.exception.code, "not_found")
                kinds = [e["event"] for e in a.events(timeout=0.5) if e["event"].startswith("call")]
                self.assertEqual(kinds, ["call_connected", "call_ended"], "the sound is not among the events")
                # A call the agent places: its first sound arrives before the call's own id.
                placed = a.place_call("@ana", sample_rate=16000)
                self.assertEqual((placed.call_id, placed.sample_rate), ("k2", 16000))
                self.assertEqual(placed.read(timeout=5), b"\x01\x00\x02\x00")
                self.assertTrue(placed.wait_connected(5))
                with self.assertRaises(AgentError):
                    a.decline_call("k9")
            self.assertEqual(placed.ended, "failed", "the program stopped under the call")
            self.assertIsNone(placed.read(timeout=1))
        finally:
            del os.environ["FAKE_AGENT_CALL"]

    def test_wrong_password(self):
        with self.assertRaises(AgentError) as e:
            agent(password="wrong")
        self.assertEqual(e.exception.code, "invalid_password")


if __name__ == "__main__":
    unittest.main()
