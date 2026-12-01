import os
import sys
import threading
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "..", "src"))

from dialog_agent import Agent, AgentError  # noqa: E402

FAKE = [sys.executable, os.path.join(os.path.dirname(__file__), "..", "..", "testing", "fake_agent.py")]


def agent(password="correct horse"):
    return Agent(binary=FAKE, password=password, number="1234 5678 9012 3456", server="http://127.0.0.1:1", data_dir="unused")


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
