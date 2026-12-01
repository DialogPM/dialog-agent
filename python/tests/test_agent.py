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

    def test_wrong_password(self):
        with self.assertRaises(AgentError) as e:
            agent(password="wrong")
        self.assertEqual(e.exception.code, "invalid_password")


if __name__ == "__main__":
    unittest.main()
