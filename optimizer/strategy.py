# SPDX-License-Identifier: MPL-2.0
"""Compile a pure ranking function to Evolith's versioned context score format."""
import ast
import json
from pathlib import Path
from copy import deepcopy
import tempfile

from common import call, digest, read, validate, write


METRICS = ("age", "successful_tools", "edited")
OPS = {ast.Add: "add", ast.Sub: "sub", ast.Mult: "mul"}


def compile_expression(node, depth=0):
    if depth > 6:
        raise ValueError("ranking expression exceeds depth limit")

    def child(expression):
        return compile_expression(expression, depth + 1)

    if isinstance(node, ast.Constant) and type(node.value) is int and -64 <= node.value <= 64:
        return {"op": "constant", "value": node.value}
    if isinstance(node, ast.UnaryOp) and isinstance(node.op, ast.USub) and isinstance(node.operand, ast.Constant):
        if type(node.operand.value) is int and 0 <= node.operand.value <= 64:
            return {"op": "constant", "value": -node.operand.value}
    if isinstance(node, ast.Name) and node.id in METRICS:
        return {"op": "metric", "name": node.id}
    if isinstance(node, ast.BinOp) and type(node.op) in OPS:
        return {"op": OPS[type(node.op)], "left": child(node.left), "right": child(node.right)}
    if isinstance(node, ast.IfExp) and isinstance(node.test, ast.Compare) and (
        len(node.test.ops) == 1 and isinstance(node.test.ops[0], ast.Gt)
    ):
        return {"op": "if_greater", "left": child(node.test.left), "right": child(node.test.comparators[0]),
                "yes": child(node.body), "no": child(node.orelse)}
    raise ValueError(f"unsupported ranking expression: {type(node).__name__}")


def compile_source(source):
    if len(source.encode()) > 8192:
        raise ValueError("ranking candidate exceeds source size limit")
    module = ast.parse(source)
    if len(module.body) != 1 or not isinstance(module.body[0], ast.FunctionDef):
        raise ValueError("candidate must define exactly one ranking function")
    func = module.body[0]
    if (func.name != "score" or func.decorator_list or func.returns or func.type_comment or
        tuple(arg.arg for arg in func.args.args) != METRICS or any(arg.annotation for arg in func.args.args) or
        any(getattr(func.args, key) for key in ("posonlyargs", "kwonlyargs", "vararg", "kwarg", "defaults")) or
        getattr(func, "type_params", None) or len(func.body) != 1 or not isinstance(func.body[0], ast.Return)):
        raise ValueError("expected def score(age, successful_tools, edited) with one return expression")
    return compile_expression(func.body[0].value)


TEST_SOURCE = """
import errno
import json
from pathlib import Path
import socket
assert not Path('/etc/passwd').exists()
try:
    socket.socket()
except PermissionError as error:
    assert error.errno == errno.EPERM
else:
    raise RuntimeError('socket is available')
scope = {"__builtins__": {}}
exec(compile(Path('/work/candidate.py').read_text(), 'candidate.py', 'exec'), scope)
values = [scope["score"](age, tools, edited)
          for age in (1, 4, 1000) for tools in (0, 1, 64) for edited in (0, 1)]
assert all(type(value) is int for value in values)
print(json.dumps(values))
"""


def strategy_genome(baseline, source, stage=None, keep=3, recall=4):
    score = compile_source(source)
    genome = deepcopy(baseline)
    name = stage or genome["entry"]
    genome["stages"][name]["context"] = {"module": "ranked@1", "keep": keep,
                                          "recall": recall, "score": score}
    identity = digest(genome)
    genome["name"] = f"g_{identity[:16]}"
    with tempfile.TemporaryDirectory(prefix="evolith-strategy-") as directory:
        root = Path(directory)
        (root / "candidate.py").write_text(source)
        result = call(["sandbox", "--workdir", root, "--", "/usr/bin/python3", "-I", "-S", "-B", "-c", TEST_SOURCE])
        if result["code"] != 0 or result["truncated"]:
            raise ValueError("isolated strategy build or security test failed")
        write(root / "genome.json", genome)
        validate(root / "genome.json")
    return genome, json.loads(result["stdout"])


def build(args):
    source = args.source.read_text()
    baseline = read(args.genome)
    genome, scores = strategy_genome(baseline, source, args.stage, args.keep, args.recall)
    args.state.mkdir(parents=True, exist_ok=True, mode=0o700)
    candidate = args.state / f"{genome['name']}.json"
    write(candidate, genome)
    plan = args.state / f"{genome['name']}-ablation.json"
    write(plan, {"levels": [{"requests": args.requests, "tokens_per_run": args.tokens_per_run,
                             "seconds_per_run": args.seconds_per_run}],
                 "genomes": {"ranked": genome, "control": baseline}})
    return {"genome": str(candidate), "ablation_plan": str(plan), "source_hash": digest(source),
            "sandbox_test_scores": scores, "status": "challenger"}
