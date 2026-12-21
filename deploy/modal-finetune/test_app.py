"""Contract checks for the fine-tuning reference without a GPU or a Modal account."""
import importlib.util
import json
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch


def decorator(*args, **kwargs):
    return lambda target: target


def load_app(state_dir):
    image = Mock()
    for method in ("apt_install", "run_commands", "pip_install", "env"):
        getattr(image, method).return_value = image
    modal = SimpleNamespace(
        Image=SimpleNamespace(debian_slim=lambda **_: image),
        Volume=SimpleNamespace(from_name=lambda *_, **__: Mock()),
        App=lambda _: SimpleNamespace(cls=decorator), concurrent=decorator, web_server=decorator,
    )
    fastapi = SimpleNamespace(
        FastAPI=lambda **_: SimpleNamespace(exception_handler=decorator, get=decorator,
                                           post=decorator, delete=decorator),
        File=lambda *_, **__: None, Form=lambda *_, **__: None,
        HTTPException=Exception, Request=object, UploadFile=object,
    )
    spec = importlib.util.spec_from_file_location("fixture_finetune_app", Path(__file__).with_name("app.py"))
    module = importlib.util.module_from_spec(spec)
    with patch.dict(sys.modules, {"modal": modal, "fastapi": fastapi,
                                  "fastapi.responses": SimpleNamespace(JSONResponse=object, Response=object),
                                  spec.name: module}), patch.dict("os.environ", {"STATE_DIR": str(state_dir)}, clear=True):
        spec.loader.exec_module(module)
    return module


class FineTuningContracts(unittest.TestCase):
    def setUp(self):
        fixture = tempfile.TemporaryDirectory()
        self.addCleanup(fixture.cleanup)
        self.root = Path(fixture.name)
        self.app = load_app(self.root)

    def test_training_data_requires_an_assistant_turn(self):
        user = {"role": "user", "content": "Question"}
        assistant = {"role": "assistant", "content": "Answer"}
        valid = {"messages": [user, assistant]}
        self.assertEqual(self.app.validate_jsonl(json.dumps(valid)), ([valid], None))
        for value, expected in [
            (b"\xff", "UTF-8"),
            ("\n", "empty"),
            (json.dumps({"messages": [user]}), "no assistant message"),
            (json.dumps(valid) + "\n{", "line 2"),
        ]:
            with self.subTest(value=value):
                records, problem = self.app.validate_jsonl(value)
                self.assertEqual(records, [])
                self.assertIn(expected, problem)

    def test_remote_model_code_requires_operator_opt_in_for_the_exact_repository(self):
        with patch.dict("os.environ", {}, clear=True):
            self.assertFalse(self.app._trusted_model_code("fixture/model"))
        with patch.dict("os.environ", {"MANAROUTER_TRUSTED_MODEL_CODE": "fixture/one, fixture/two"}, clear=True):
            self.assertTrue(self.app._trusted_model_code("fixture/two"))
            self.assertFalse(self.app._trusted_model_code("fixture/two-other"))

    def test_cancellation_releases_the_single_training_slot(self):
        store = self.app.STORE
        line = {"messages": [{"role": "assistant", "content": "Fixture reply"}]}
        upload = store.create_file("train.jsonl", "fine-tune", json.dumps(line).encode())
        request = {"training_file": upload["id"], "model": "fixture/model"}
        job = store.create_job(request)
        with self.assertRaises(self.app.ApiError) as blocked:
            store.create_job(request)
        self.assertEqual(blocked.exception.status_code, 409)
        self.assertEqual(store.cancel_job(job["id"])["status"], "cancelled")
        reopened = self.app.Store(self.root)
        self.assertEqual(reopened.get_job(job["id"])["status"], "cancelled")
        self.assertNotEqual(reopened.create_job(request)["id"], job["id"])


if __name__ == "__main__":
    unittest.main(verbosity=2)
