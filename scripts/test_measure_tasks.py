import importlib.util
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location("measure_tasks", Path(__file__).with_name("measure-tasks.py"))
measure = importlib.util.module_from_spec(spec)
spec.loader.exec_module(measure)

STEP = "drive observe_ms=100 encode_ms=10 infer_ms=2000 act_ms=300 arrive_ms=200 first_text_ms=900 first_action_ms={} steps={}"


class MeasureTasksTest(unittest.TestCase):
    def test_steps_add_up_and_the_rest_is_other(self):
        lines = ["other log line", STEP.format(1200, "Type:changed,Key:no_effect"), STEP.format("-", ""), "task total_ms=5000 first_input_ms=2400 requests=2"]
        result = measure.summarize(lines)
        self.assertEqual(result["screen"], 220)
        self.assertEqual(result["model"], 4000)
        self.assertEqual(result["landing"], 400)
        self.assertEqual(result["other"], 180)
        self.assertEqual(result["first token"], 1800)
        self.assertEqual(result["early"], 800)
        self.assertEqual((result["actions"], result["failed"]), (2, 1))

    def test_unfinished_task_is_not_reported_as_a_time(self):
        self.assertIsNone(measure.summarize([STEP.format(1200, "")]))

    def test_table_uses_medians_and_marks_missing_values(self):
        def run(total):
            return measure.summarize([f"task total_ms={total} first_input_ms=- requests=0"])

        rows = measure.table({"a": [(True, run(10)), (False, run(30)), (True, run(1000))]}).splitlines()
        self.assertEqual(rows[2], "| a | 2 of 3 | 30 | - | 0 | 0 | 0 | 0 | 0 | - | 0 | 0 | 30 | - |")


if __name__ == "__main__":
    unittest.main()
