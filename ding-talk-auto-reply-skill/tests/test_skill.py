#!/usr/bin/env python3
"""Comprehensive unit & end-to-end integration tests for the DingTalk Auto Reply WorkBuddy Skill."""

from __future__ import annotations

import ast
import datetime as dt
import json
import os
import stat
import subprocess
import sys
import tempfile
import time
import unittest
import uuid
import zipfile
from pathlib import Path

SKILL_ROOT = Path(__file__).resolve().parent.parent / "dingtalk-auto-reply"
SCRIPTS_DIR = SKILL_ROOT / "scripts"
sys.path.insert(0, str(SCRIPTS_DIR))
sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import config_store as cs
import dws_client as dc
import qrcode_pure as qr
import wechat_ilink as wx
import worker_engine as we
from package_workbuddy_zip import build_zip


class TestConfigStore(unittest.TestCase):
    def test_rule_defaults_and_validation(self) -> None:
        rule = cs.validate_rule_input(
            {"name": "测试规则", "groupIds": ["name:项目群"], "replyText": ""},
            is_new=True,
        )
        self.assertEqual(rule.reply_delay_seconds, 10)
        self.assertEqual(rule.reply_cooldown_minutes, 3)
        self.assertEqual(rule.schedule_start, "08:00")
        self.assertEqual(rule.schedule_end, "22:00")
        self.assertTrue(rule.ai_tag)
        self.assertFalse(rule.windows_notify)
        self.assertFalse(rule.wechat_notify)
        self.assertEqual(rule.reply_text, "")

        # Must require at least one group or person
        with self.assertRaises(ValueError):
            cs.validate_rule_input({"name": "空范围", "replyText": "ok"}, is_new=True)

        # Invalid regex rejected
        with self.assertRaises(ValueError):
            cs.validate_rule_input(
                {
                    "name": "坏正则",
                    "groupIds": ["cid-1"],
                    "triggers": ["[unclosed"],
                    "triggerMode": "regex",
                },
                is_new=True,
            )

        # Out-of-bounds delay rejected
        with self.assertRaises(ValueError):
            cs.validate_rule_input(
                {
                    "name": "超长延迟",
                    "groupIds": ["cid-1"],
                    "replyDelaySeconds": cs.MAX_REPLY_DELAY_SECONDS + 1,
                },
                is_new=True,
            )

    def test_schedule_daytime_overnight_and_weekdays(self) -> None:
        self.assertTrue(cs.in_schedule_window(8 * 60, 8 * 60, 22 * 60))
        self.assertFalse(cs.in_schedule_window(22 * 60, 8 * 60, 22 * 60))
        self.assertTrue(cs.in_schedule_window(23 * 60, 22 * 60, 8 * 60))
        self.assertTrue(cs.in_schedule_window(7 * 60 + 59, 22 * 60, 8 * 60))
        self.assertFalse(cs.in_schedule_window(8 * 60, 22 * 60, 8 * 60))

        friday = dt.date(2026, 8, 14)
        saturday = dt.date(2026, 8, 15)
        sunday = dt.date(2026, 8, 16)

        rule = cs.RuleConfig(
            id=str(uuid.uuid4()),
            name="下班值守",
            group_ids=["cid-1"],
            schedule_start="18:30",
            schedule_end="08:30",
            schedule_days=[1, 2, 3, 4, 5],
            schedule_auto_start=True,
        )
        self.assertTrue(cs.rule_in_schedule_on(rule, friday, 22 * 60))
        self.assertEqual(cs.schedule_window_key(rule, saturday, 3 * 60), friday)
        self.assertFalse(cs.rule_in_schedule_on(rule, saturday, 22 * 60))
        self.assertTrue(cs.rule_should_auto_start(rule, False, None, friday))
        self.assertFalse(cs.rule_should_auto_start(rule, False, friday, friday))

        weekend_rule = cs.RuleConfig(
            id=str(uuid.uuid4()),
            name="周末",
            group_ids=["cid-1"],
            schedule_days=[6, 7],
        )
        self.assertFalse(cs.rule_in_schedule_on(weekend_rule, friday, 12 * 60))
        self.assertTrue(cs.rule_in_schedule_on(weekend_rule, saturday, 12 * 60))
        self.assertTrue(cs.rule_in_schedule_on(weekend_rule, sunday, 23 * 60))
        self.assertEqual(cs.format_schedule_summary(weekend_rule), "周末 全天")

    def test_atomic_persistence_backup_recovery_and_import(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            data_dir = Path(tmp)
            rule = cs.validate_rule_input(
                {"name": "规则一", "groupIds": ["id:cid-1"], "replyText": "收到"},
                is_new=True,
            )
            cs.save_rules(data_dir, [rule])
            self.assertTrue(cs.config_path(data_dir).exists())
            self.assertFalse(Path(f"{cs.config_path(data_dir)}.tmp").exists())
            self.assertFalse(Path(f"{cs.config_path(data_dir)}.bak").exists())

            # Simulate crash leaving only .bak
            bak = Path(f"{cs.config_path(data_dir)}.bak")
            cs.config_path(data_dir).rename(bak)
            recovered = cs.load_rules(data_dir)
            self.assertEqual(len(recovered), 1)
            self.assertEqual(recovered[0].name, "规则一")

            # Desktop-compatible import (both object wrapper and bare array)
            imported = cs.parse_import_rules_json(
                json.dumps(
                    {
                        "rules": [
                            {
                                "id": "legacy-id",
                                "name": "导入规则",
                                "groupIds": ["name:研发群"],
                                "replyText": "收到",
                                "scheduleDays": [1, 2, 3, 4, 5],
                                "triggerMode": "all",
                                "cooldownScope": "conversation",
                            }
                        ]
                    },
                    ensure_ascii=False,
                )
            )
            self.assertEqual(len(imported), 1)
            self.assertNotEqual(imported[0].id, "legacy-id")
            self.assertEqual(imported[0].trigger_mode, "all")
            self.assertEqual(imported[0].cooldown_scope, "conversation")

    def test_tail_log_and_filter(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "rule-test.log"
            with open(path, "w", encoding="utf-8") as f:
                for i in range(1200):
                    tag = "命中消息" if i == 1150 else "普通日志"
                    f.write(f"[2026-12-15 10:00:00] line-{i:04d} {tag} 填充内容填充内容填充内容填充内容填充内容\n")
            self.assertGreater(path.stat().st_size, cs.LOG_TAIL_BYTES)
            tail = cs.read_tail_log_lines(path, max_lines=50)
            self.assertEqual(len(tail), 50)
            self.assertIn("line-1199", tail[-1])
            filtered = cs.read_tail_log_lines(path, max_lines=50, keyword="命中消息")
            self.assertEqual(len(filtered), 1)
            self.assertIn("line-1150", filtered[0])


class TestDwsClient(unittest.TestCase):
    def test_auth_bus_and_cli_probe_classification(self) -> None:
        info = dc.parse_auth_info_json(
            '{"authenticated":true,"user_name":"张三","corp_name":"星海科技"}'.encode("utf-8")
        )
        self.assertTrue(info.authenticated)
        self.assertEqual(info.account_name, "张三")
        self.assertEqual(info.corp_name, "星海科技")
        self.assertFalse(dc.parse_auth_info_json(b'{"authenticated":false}').authenticated)

        self.assertTrue(
            dc.event_bus_running_json(
                b'{"bus":{"entry":{"holder_pid":123,"state":"running"},"live":{"source_state":{"state":"connected"}}}}'
            )
        )
        self.assertFalse(
            dc.event_bus_running_json(b'{"bus":{"entry":{"holder_pid":0,"state":"not_running"}}}')
        )

        self.assertEqual(
            dc.evaluate_cli_probe_output(True, b'{"ok":true,"result":{"groups":[]}}', b"")["status"],
            "ok",
        )
        self.assertEqual(
            dc.evaluate_cli_probe_output(
                False, b"", "CLI_ORG_NOT_AUTHORIZED: 组织尚未开启CLI数据访问权限".encode("utf-8")
            )["status"],
            "blocked",
        )
        self.assertEqual(
            dc.evaluate_cli_probe_output(False, b"", b"token expired, please login")["status"],
            "unauthenticated",
        )
        self.assertEqual(
            dc.evaluate_cli_probe_output(False, b"", b"dial tcp: connection timed out")["status"],
            "error",
        )

    def test_npm_shim_detection_and_ranking(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            pkg = root / "node_modules" / "dingtalk-workspace-cli"
            (pkg / "bin").mkdir(parents=True)
            (pkg / "vendor").mkdir(parents=True)
            (root / "node.exe").write_bytes(b"")
            (root / "dws.cmd").write_bytes(b"")
            (pkg / "bin" / "dws.js").write_bytes(b"")
            (pkg / "vendor" / "dws.exe").write_bytes(b"")

            rt = dc.dws_runtime(root / "dws.cmd")
            self.assertIsNotNone(rt)
            assert rt is not None
            self.assertEqual(rt.program, pkg / "vendor" / "dws.exe")
            self.assertIsNone(rt.script)

            (pkg / "vendor" / "dws.exe").unlink()
            rt2 = dc.dws_runtime(root / "dws.cmd")
            self.assertIsNotNone(rt2)
            assert rt2 is not None
            self.assertEqual(rt2.program, root / "node.exe")
            self.assertEqual(rt2.script, pkg / "bin" / "dws.js")

        # Group and person resolution
        groups = [
            {"title": "项目群-归档", "openConversationId": "cid-old"},
            {"title": "项目群", "openConversationId": "cid-cur"},
        ]
        self.assertEqual(dc.choose_group_id(groups, "项目群"), "cid-cur")

        people = [
            {"name": "张小三", "nick": "小张", "flowerName": "", "userId": "u2", "openDingTalkId": "Di2"},
            {"name": "外部客户", "nick": "老王", "flowerName": "", "userId": "", "openDingTalkId": "Di-ext"},
        ]
        self.assertEqual(dc.choose_person_target(people, "小张"), ("--user", "u2"))
        self.assertEqual(dc.choose_person_target(people, "老王"), ("--open-dingtalk-id", "Di-ext"))


class TestWorkerEngine(unittest.TestCase):
    def test_event_parsing_matching_templates_and_idempotency(self) -> None:
        ev = we.parse_event(
            json.dumps(
                {
                    "type": "user_im_message_receive_group",
                    "message_id": "msg-1",
                    "conversation_id": "cid-1",
                    "sender": "张三",
                    "sender_open_dingtalk_id": "Di-sender",
                    "content": "@我自己 请发一下报价单",
                    "event_time": 1700000000,
                    "mentions": [{"openDingtalkId": "Di-me"}],
                },
                ensure_ascii=False,
            )
        )
        self.assertEqual(ev.occurred_at_ms, 1700000000000)
        self.assertTrue(ev.is_group)
        self.assertIn("Di-me", ev.mentioned_ids)

        identity = we.SelfIdentity(open_dingtalk_id="Di-me", user_id="u-me", display_names=["我自己"])
        self.assertTrue(we.event_mentions_self(ev, identity))

        rule = cs.RuleConfig(
            id="11111111-1111-1111-1111-111111111111",
            name="售后答疑",
            group_ids=["id:cid-1"],
            triggers=["报价"],
            trigger_mode="any",
            exclude_keywords=["已报价"],
            only_at_me=True,
            reply_text="{sender} 你好，规则 {rule} 在 {time} 收到：{content}\n---\n备用回复 {date}",
            ai_tag=False,
            mention_sender=True,
        )
        source = we.EventSource(kind="group", target="id:cid-1", label="群 id:cid-1")
        self.assertTrue(we.rule_matches_with_context(rule, source, ev, identity, []))

        # Exclude keyword blocks match
        ev_excluded = we.parse_event(
            json.dumps(
                {
                    "type": "user_im_message_receive_group",
                    "message_id": "msg-2",
                    "conversation_id": "cid-1",
                    "sender": "张三",
                    "sender_open_dingtalk_id": "Di-sender",
                    "content": "@我自己 已报价不用回",
                    "event_time": 1700000001000,
                    "is_at_me": True,
                },
                ensure_ascii=False,
            )
        )
        self.assertFalse(we.rule_matches_with_context(rule, source, ev_excluded, identity, []))

        # Template rendering & variant splitting
        variants = we.split_reply_variants(rule.reply_text)
        self.assertEqual(len(variants), 2)
        self.assertEqual(we.split_reply_variants("话术一\n—-\n话术二"), ["话术一", "话术二"])
        self.assertEqual(we.split_reply_variants("话术一\n——\n话术二"), ["话术一", "话术二"])
        self.assertEqual(we.split_reply_variants("话术一---话术二"), ["话术一", "话术二"])
        self.assertEqual(
            we.split_reply_variants("资料：https://example.com/a---b --- 收到"),
            ["资料：https://example.com/a---b", "收到"],
        )
        self.assertEqual(
            we.split_reply_variants("你好——我在开会"),
            ["你好——我在开会"],
        )
        self.assertEqual(we.split_reply_variants("---\n———"), [])
        with self.assertRaises(ValueError):
            cs.validate_rule_input(
                {"name": "仅分隔符", "groupIds": ["cid-1"], "replyText": "---\n---"},
                is_new=True,
            )

        # Burst cooldown checks (active, in-flight, pending, delay > cooldown)
        self.assertEqual(
            we.check_enqueue_cooldown("cid-1", 3, 10, 102.0, {}, None, 110.0),
            ("pending", 0.0),
        )
        self.assertEqual(
            we.check_enqueue_cooldown("cid-1", 3, 10, 110.0, {}, "cid-1", None),
            ("in_flight", 0.0),
        )
        self.assertIsNone(
            we.check_enqueue_cooldown("cid-2", 3, 10, 110.0, {}, "cid-1", None),
        )
        self.assertIsNone(
            we.check_enqueue_cooldown("cid-1", 1, 120, 170.0, {}, None, 220.0),
        )
        active_skip = we.check_enqueue_cooldown("cid-1", 1, 10, 115.0, {"cid-1": 100.0}, None, None)
        self.assertIsNotNone(active_skip)
        self.assertEqual(active_skip[0], "active")
        self.assertAlmostEqual(active_skip[1], 45.0)

        rendered = we.render_reply_template(
            variants[0], rule, ev, now=dt.datetime(2026, 12, 15, 15, 30)
        )
        self.assertIn("张三", rendered)
        self.assertIn("售后答疑", rendered)
        self.assertIn("15:30", rendered)

        # Single-pass template rendering does not expand tokens inside incoming content
        ev_injected = we.parse_event(
            json.dumps(
                {
                    "type": "user_im_message_receive_group",
                    "message_id": "msg-inj",
                    "conversation_id": "cid-1",
                    "sender": "张三",
                    "sender_open_dingtalk_id": "Di-sender",
                    "content": "请核对 {rule} {time}",
                    "event_time": 1700000002000,
                },
                ensure_ascii=False,
            )
        )
        self.assertEqual(
            we.render_reply_template("收到：{content}", rule, ev_injected, now=dt.datetime(2026, 12, 15, 15, 30)),
            "收到：请核对 {rule} {time}",
        )

        # Deterministic idempotency UUID & command args
        u1 = we.idempotency_uuid(rule.id, "msg-1")
        u2 = we.idempotency_uuid(rule.id, "msg-1")
        self.assertEqual(u1, u2)
        uuid.UUID(u1)

        cmd = we.reply_command_args(rule, ev, source, "收到")
        self.assertEqual(cmd[:3], ["chat", "message", "reply"])
        self.assertIn("--ai-tag=false", cmd)
        self.assertIn("--at-open-dingtalk-ids", cmd)

        # Group without mention_sender uses `chat message send --group`
        rule.mention_sender = False
        cmd_plain = we.reply_command_args(rule, ev, source, "收到")
        self.assertEqual(cmd_plain[:4], ["chat", "message", "send", "--group"])

    def test_freshness_tracker_history_and_clock_skew_calibration(self) -> None:
        start_ms = 1_700_000_100_000
        start_mono = 100.0
        tracker = we.EventFreshnessTracker(start_ms, start_mono)

        # Early replay before start -> ignored
        ok, notice = tracker.evaluate(start_ms - 5_000, 1.0, start_mono + 1.0)
        self.assertFalse(ok)
        self.assertIn("历史消息", notice or "")

        # Local clock 30s ahead of server: after replay guard window (10s), two consistent live events calibrate
        ok1, _ = tracker.evaluate(start_ms - 18_000, 12.0, start_mono + 12.0)  # lag = 30s
        self.assertFalse(ok1)
        ok2, notice2 = tracker.evaluate(start_ms - 15_000, 15.0, start_mono + 15.0)  # lag = 30s
        self.assertTrue(ok2)
        self.assertIn("自动校正", notice2 or "")


class TestQrAndWechat(unittest.TestCase):
    def test_pure_qr_code_spec_and_rendering(self) -> None:
        # Format bits L-0 == 0x77C4 (ISO/IEC 18004)
        self.assertEqual(qr._format_bits_l(0), 0x77C4)
        # Version 7 BCH(18,6) == 0x07C94 (ISO/IEC 18004 Annex D)
        self.assertEqual(qr._version_bits(7), 0x07C94)

        def decode_qr_byte_mode(matrix: list) -> str:
            size = len(matrix)
            version = (size - 17) // 4
            self.assertEqual(size, 17 + 4 * version)

            # Read Copy 1 & Copy 2 format info and ensure both match and pass BCH(15,5)
            coords_1 = [
                (8, 0), (8, 1), (8, 2), (8, 3), (8, 4), (8, 5),
                (8, 7), (8, 8), (7, 8),
                (5, 8), (4, 8), (3, 8), (2, 8), (1, 8), (0, 8),
            ]
            f1 = 0
            for r, c in coords_1:
                f1 = (f1 << 1) | (1 if matrix[r][c] else 0)
            f2 = 0
            for i in range(7):
                f2 = (f2 << 1) | (1 if matrix[size - 1 - i][8] else 0)
            for i in range(8):
                f2 = (f2 << 1) | (1 if matrix[8][size - 8 + i] else 0)
            self.assertEqual(f1, f2, "Format info copy 1 and copy 2 mismatch")

            unmasked_fmt = f1 ^ 0x5412
            ecc_level = (unmasked_fmt >> 13) & 0b11
            mask_id = (unmasked_fmt >> 10) & 0b111
            self.assertEqual(ecc_level, 0b01)  # ECC Level L
            self.assertEqual(f1, qr._format_bits_l(mask_id))

            if version >= 7:
                v1 = 0
                v2 = 0
                for i in range(18):
                    a = size - 11 + (i % 3)
                    b = i // 3
                    if matrix[a][b]:
                        v1 |= 1 << i
                    if matrix[b][a]:
                        v2 |= 1 << i
                self.assertEqual(v1, v2)
                self.assertEqual(v1, qr._version_bits(version))

            _, is_func = qr._build_base_matrix(version)
            ec_cw, g1_cnt, g1_dcw, g2_cnt, g2_dcw = qr._VERSION_SPEC_L[version]
            total_cw = g1_cnt * (g1_dcw + ec_cw) + g2_cnt * (g2_dcw + ec_cw)

            bits = []
            right = size - 1
            upward = True
            while right >= 1:
                if right == 6:
                    right -= 1
                rows = range(size - 1, -1, -1) if upward else range(size)
                for r in rows:
                    for c in (right, right - 1):
                        if not is_func[r][c]:
                            val = matrix[r][c]
                            if qr._mask_condition(mask_id, r, c):
                                val = not val
                            bits.append(1 if val else 0)
                upward = not upward
                right -= 2

            codewords = []
            for i in range(total_cw):
                byte = 0
                for b in bits[i * 8 : (i + 1) * 8]:
                    byte = (byte << 1) | b
                codewords.append(byte)

            # De-interleave blocks and verify Reed-Solomon syndromes == 0
            block_lens = [g1_dcw] * g1_cnt + [g2_dcw] * g2_cnt
            data_blocks = [[] for _ in block_lens]
            ec_blocks = [[] for _ in block_lens]
            pos = 0
            for i in range(max(block_lens)):
                for b_idx, blen in enumerate(block_lens):
                    if i < blen:
                        data_blocks[b_idx].append(codewords[pos])
                        pos += 1
            for _ in range(ec_cw):
                for b_idx in range(len(block_lens)):
                    ec_blocks[b_idx].append(codewords[pos])
                    pos += 1

            for dblk, eblk in zip(data_blocks, ec_blocks):
                # Evaluate full codeword polynomial at alpha^0 .. alpha^(ec_cw-1): must all be 0
                full = dblk + eblk
                for root_idx in range(ec_cw):
                    alpha = qr._GF_EXP[root_idx]
                    acc = 0
                    for coeff in full:
                        acc = qr._gf_mul(acc, alpha) ^ coeff
                    self.assertEqual(acc, 0, f"RS syndrome non-zero at v={version} root={root_idx}")

            data_bytes = [b for blk in data_blocks for b in blk]
            dbits = [(b >> (7 - i)) & 1 for b in data_bytes for i in range(8)]
            mode = (dbits[0] << 3) | (dbits[1] << 2) | (dbits[2] << 1) | dbits[3]
            self.assertEqual(mode, 0b0100)
            cnt_len = 8 if version <= 9 else 16
            length = 0
            for b in dbits[4 : 4 + cnt_len]:
                length = (length << 1) | b
            raw = bytearray()
            start = 4 + cnt_len
            for i in range(length):
                byte = 0
                for b in dbits[start + i * 8 : start + (i + 1) * 8]:
                    byte = (byte << 1) | b
                raw.append(byte)
            return raw.decode("utf-8")

        # Test across V1, V2, V4, V6, V7, V10, V14, V15 (including multi-group interleaving & version info)
        payloads = [
            "HELLO WORLD",
            "https://liteapp.weixin.qq.com/q/test?token=abc1234567890",
            "https://ilinkai.weixin.qq.com/qr/login?" + "x" * 100,
            "https://ilinkai.weixin.qq.com/qr/login?" + "y" * 160,
            "https://ilinkai.weixin.qq.com/qr/login?" + "z" * 240,
            "https://ilinkai.weixin.qq.com/qr/login?" + "w" * 440,
            "中文UTF8测试-https://ilinkai.weixin.qq.com/qr",
        ]
        for payload in payloads:
            matrix = qr.encode_qr(payload)
            size = len(matrix)
            self.assertGreaterEqual(size, 21)
            self.assertEqual((size - 17) % 4, 0)
            self.assertTrue(matrix[0][0])
            self.assertTrue(matrix[3][3])
            self.assertFalse(matrix[1][1])
            self.assertTrue(matrix[size - 8][8])
            self.assertEqual(decode_qr_byte_mode(matrix), payload)

            svg = qr.render_svg(matrix)
            self.assertIn("<svg", svg)
            html_doc = qr.render_html_page(matrix)
            self.assertIn("绑定通知", html_doc)
            ascii_art = qr.render_terminal_halfblocks(matrix)
            self.assertTrue(len(ascii_art.splitlines()) > 10)

    def test_wechat_host_security_and_updates_binding(self) -> None:
        for allowed in (
            "https://ilinkai.weixin.qq.com",
            "https://shard.weixin.qq.com/",
            "https://a.b.weixin.qq.com:443",
        ):
            self.assertTrue(wx.validate_base_url(allowed).startswith("https://"))

        for rejected in (
            "http://ilinkai.weixin.qq.com",
            "https://weixin.qq.com",
            "https://evilweixin.qq.com",
            "https://a.weixin.qq.com.evil.test",
            "https://a.weixin.qq.com:8443",
            "https://a.weixin.qq.com/path",
            "https://a.weixin.qq.com@evil.test",
        ):
            with self.assertRaises(ValueError, msg=rejected):
                wx.validate_base_url(rejected)

        creds = {
            "bot_id": "bot-1",
            "scanner_user_id": "scanner-1",
            "base_url": wx.FIXED_BASE_URL,
            "token": "tok-1",
        }
        state = {"credentials": dict(creds), "context": None, "get_updates_buf": "", "last_error": None}

        # Stranger cannot bind
        ack = wx.apply_updates(
            state,
            creds,
            {
                "msgs": [
                    {
                        "from_user_id": "stranger",
                        "item_list": [{"type": 1, "text_item": {"text": "绑定通知"}}],
                        "context_token": "ctx-bad",
                    }
                ]
            },
        )
        self.assertFalse(ack)
        self.assertIsNone(state["context"])

        # Scanner binds with exact `绑定通知`
        ack = wx.apply_updates(
            state,
            creds,
            {
                "get_updates_buf": "cursor-1",
                "msgs": [
                    {
                        "from_user_id": "scanner-1",
                        "item_list": [{"type": 1, "text_item": {"text": "绑定通知"}}],
                        "context_token": "ctx-ok-1",
                    }
                ],
            },
        )
        self.assertTrue(ack)
        self.assertEqual(state["context"]["context_token"], "ctx-ok-1")
        self.assertEqual(state["get_updates_buf"], "cursor-1")

        # Subsequent normal message from scanner silently refreshes context_token without re-acking
        ack2 = wx.apply_updates(
            state,
            creds,
            {
                "msgs": [
                    {
                        "from_user_id": "scanner-1",
                        "item_list": [{"type": 1, "text_item": {"text": "你好"}}],
                        "context_token": "ctx-ok-2",
                    }
                ]
            },
        )
        self.assertFalse(ack2)
        self.assertEqual(state["context"]["context_token"], "ctx-ok-2")

    def test_wechat_poll_login_state_machine(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            data_dir = Path(tmp)
            session = {
                "sessionId": "sess-1",
                "qrcode": "qr-1",
                "pollBaseUrl": wx.FIXED_BASE_URL,
                "verifyCode": "123456",
                "startedAt": time.time(),
            }
            wx._save_login_session(data_dir, session)

            # Older poll (sent_verify_code=None) returning need_verifycode preserves newly submitted code
            v1 = wx._apply_poll_response(data_dir, session, None, {"status": "need_verifycode"})
            self.assertEqual(v1["status"], "waiting")
            self.assertEqual(session["verifyCode"], "123456")

            # Poll that sent 123456 and got rejected clears code and asks for new digits
            v2 = wx._apply_poll_response(data_dir, session, "123456", {"status": "need_verifycode"})
            self.assertEqual(v2["status"], "verify")
            self.assertIn("不正确", v2["message"])
            self.assertIsNone(session["verifyCode"])

            # Redirect to trusted shard host
            v3 = wx._apply_poll_response(
                data_dir, session, None, {"status": "scaned_but_redirect", "redirect_host": "shard.weixin.qq.com"}
            )
            self.assertEqual(v3["status"], "scanned")
            self.assertEqual(session["pollBaseUrl"], "https://shard.weixin.qq.com")

            # Confirmed saves credentials and clears session
            v4 = wx._apply_poll_response(
                data_dir,
                session,
                None,
                {
                    "status": "confirmed",
                    "bot_token": "tok-live",
                    "ilink_bot_id": "bot-live",
                    "ilink_user_id": "user-live",
                    "baseurl": "https://ilinkai.weixin.qq.com",
                },
            )
            self.assertEqual(v4["status"], "connected")
            self.assertTrue(v4["authenticated"])
            self.assertFalse(v4["bound"])
            self.assertIsNone(wx._load_login_session(data_dir))
            st = wx.get_status(data_dir)
            self.assertTrue(st["authenticated"])
            self.assertFalse(st["bound"])


class TestInProcessSupervisor(unittest.TestCase):
    def test_supervisor_start_listen_reply_and_schedule_reconcile(self) -> None:
        import daemon

        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            data_dir = tmp_dir / "data"
            fake_dws = tmp_dir / "fake_dws.py"
            reply_capture = tmp_dir / "replies.jsonl"

            script = f"""#!{sys.executable}
import json, sys, time
args = sys.argv[1:]
if args[:2] == ["auth", "status"]:
    print(json.dumps({{"authenticated": True, "user_name": "本人", "corp_name": "测试", "user_id": "u-me", "open_dingtalk_id": "Di-me"}}))
elif args[:3] == ["contact", "user", "get-self"]:
    print(json.dumps({{"userId": "u-me", "openDingTalkId": "Di-me", "name": "本人"}}))
elif args[:2] == ["event", "+listen-im"]:
    now_ms = int(time.time() * 1000)
    print(json.dumps({{"type": "user_im_message_receive_group", "message_id": "m-old", "conversation_id": "cid-1", "sender": "张三", "sender_open_dingtalk_id": "Di-1", "content": "报价", "event_time": now_ms - 60000}}, ensure_ascii=False), flush=True)
    time.sleep(0.45)
    print(json.dumps({{"type": "user_im_message_receive_group", "message_id": "m-new", "conversation_id": "cid-1", "sender": "张三", "sender_open_dingtalk_id": "Di-1", "content": "请发报价", "event_time": int(time.time() * 1000) + 500}}, ensure_ascii=False), flush=True)
    sys.stdin.read()
elif args[:3] in (["chat", "message", "send"], ["chat", "message", "reply"]):
    with open({str(reply_capture)!r}, "a", encoding="utf-8") as f:
        f.write(json.dumps(args, ensure_ascii=False) + "\\n")
    print(json.dumps({{"message_id": "m-sent"}}))
else:
    print(json.dumps({{"ok": True}}))
"""
            fake_dws.write_text(script, encoding="utf-8")
            fake_dws.chmod(fake_dws.stat().st_mode | stat.S_IEXEC)

            old_env = os.environ.get("DWS_PATH")
            os.environ["DWS_PATH"] = str(fake_dws)
            sup = daemon.DaemonSupervisor(data_dir)
            try:
                rule = cs.validate_rule_input(
                    {
                        "name": "实时测试",
                        "groupIds": ["id:cid-1"],
                        "triggers": ["报价"],
                        "replyText": "{sender} 收到！",
                        "replyDelaySeconds": 0,
                        "replyCooldownMinutes": 3,
                        "scheduleStart": "",
                        "scheduleEnd": "",
                        "scheduleAutoStart": True,
                        "mentionSender": True,
                    },
                    is_new=True,
                )
                cs.save_rules(data_dir, [rule])

                # Schedule reconciler auto-starts the rule
                sup.reconcile_schedules()
                self.assertIn(rule.id, sup.status_view()["runningRules"])

                deadline = time.monotonic() + 6.0
                while time.monotonic() < deadline:
                    if reply_capture.exists() and reply_capture.read_text(encoding="utf-8").strip():
                        break
                    time.sleep(0.1)
                self.assertTrue(reply_capture.exists())
                sent = [json.loads(l) for l in reply_capture.read_text(encoding="utf-8").splitlines() if l.strip()]
                self.assertEqual(len(sent), 1)
                self.assertIn("张三 收到！", sent[0])

                # Manual stop suppresses auto-start for current window
                sup.stop_rule(rule.id, suppress_auto_start=True)
                self.assertNotIn(rule.id, sup.status_view()["runningRules"])
                sup.reconcile_schedules()
                self.assertNotIn(rule.id, sup.status_view()["runningRules"])

                logs = cs.read_tail_log_lines(cs.log_path(data_dir, rule.id), 50)
                joined = "\n".join(logs)
                self.assertIn("已忽略规则启动前的历史消息", joined)
                self.assertIn("命中消息", joined)
                self.assertIn("自动回复成功", joined)
            finally:
                sup.shutdown()
                if old_env is None:
                    os.environ.pop("DWS_PATH", None)
                else:
                    os.environ["DWS_PATH"] = old_env


class TestEndToEndDaemonAndCli(unittest.TestCase):
    def _write_fake_dws(self, path: Path, reply_capture: Path) -> None:
        script = f"""#!{sys.executable}
import json, os, sys, time

args = sys.argv[1:]
if args[:2] == ["auth", "status"]:
    print(json.dumps({{"authenticated": True, "user_name": "本人测试", "corp_name": "测试企业", "user_id": "u-self", "open_dingtalk_id": "Di-self"}}))
elif args[:2] == ["chat", "search"]:
    print(json.dumps({{"ok": True, "result": {{"groups": [{{"title": "研发测试群", "openConversationId": "cid-dev-1"}}], "hasMore": False}}}}))
elif args[:3] == ["contact", "user", "get-self"]:
    print(json.dumps({{"userId": "u-self", "openDingTalkId": "Di-self", "name": "本人测试"}}))
elif args[:2] == ["event", "+listen-im"]:
    # Emit one old historical event (must be ignored) and one fresh event (must trigger reply)
    now_ms = int(time.time() * 1000)
    old_evt = {{
        "type": "user_im_message_receive_group",
        "message_id": "msg-old",
        "conversation_id": "cid-dev-1",
        "sender": "同事A",
        "sender_open_dingtalk_id": "Di-colleague",
        "content": "请发报价",
        "event_time": now_ms - 60000,
    }}
    print(json.dumps(old_evt, ensure_ascii=False), flush=True)
    time.sleep(0.5)
    fresh_evt = {{
        "type": "user_im_message_receive_group",
        "message_id": "msg-fresh-1",
        "conversation_id": "cid-dev-1",
        "sender": "同事A",
        "sender_open_dingtalk_id": "Di-colleague",
        "content": "请发报价",
        "event_time": int(time.time() * 1000) + 500,
    }}
    print(json.dumps(fresh_evt, ensure_ascii=False), flush=True)
    # Wait until stdin closes
    sys.stdin.read()
elif args[:3] in (["chat", "message", "send"], ["chat", "message", "reply"]):
    with open({str(reply_capture)!r}, "a", encoding="utf-8") as f:
        f.write(json.dumps(args, ensure_ascii=False) + "\\n")
    print(json.dumps({{"message_id": "msg-sent-1"}}))
else:
    print(json.dumps({{"ok": True}}))
"""
        path.write_text(script, encoding="utf-8")
        path.chmod(path.stat().st_mode | stat.S_IEXEC)

    def _run_cli(self, data_dir: Path, dws_path: Path, *cli_args: str) -> dict:
        env = os.environ.copy()
        env["DWS_PATH"] = str(dws_path)
        proc = subprocess.run(
            [sys.executable, str(SCRIPTS_DIR / "cli.py"), "--data-dir", str(data_dir), *cli_args],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            timeout=25.0,
            check=False,
        )
        stdout = proc.stdout.decode("utf-8", errors="replace").strip()
        self.assertTrue(stdout, f"CLI produced empty stdout; stderr={proc.stderr.decode('utf-8', errors='replace')}")
        parsed = json.loads(stdout)
        return parsed

    def test_full_cli_daemon_listen_reply_update_export_shutdown(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            data_dir = tmp_dir / "data"
            fake_dws = tmp_dir / "fake_dws.py"
            reply_capture = tmp_dir / "replies.jsonl"
            self._write_fake_dws(fake_dws, reply_capture)

            try:
                # 1. env check
                env_res = self._run_cli(data_dir, fake_dws, "env")
                self.assertTrue(env_res["ok"])
                self.assertTrue(env_res["dws"]["available"])
                self.assertTrue(env_res["dws"]["authenticated"])
                self.assertEqual(env_res["dws"]["cliAccess"]["status"], "ok")

                # 2. search groups
                sg = self._run_cli(data_dir, fake_dws, "search", "groups", "--query", "研发")
                self.assertTrue(sg["ok"])
                self.assertEqual(sg["groups"][0]["ruleValue"], "id:cid-dev-1")

                # 3. create rule via --json-file and start immediately
                rule_file = tmp_dir / "rule.json"
                rule_file.write_text(
                    json.dumps(
                        {
                            "name": "研发报价助手",
                            "groupIds": ["id:cid-dev-1"],
                            "triggers": ["报价"],
                            "replyText": "{sender} 您好，已收到您的报价询问！",
                            "replyDelaySeconds": 0,
                            "replyCooldownMinutes": 3,
                            "scheduleStart": "",
                            "scheduleEnd": "",
                            "mentionSender": True,
                            "aiTag": True,
                        },
                        ensure_ascii=False,
                    ),
                    encoding="utf-8",
                )
                created = self._run_cli(
                    data_dir, fake_dws, "rule", "create", "--json-file", str(rule_file), "--start"
                )
                self.assertTrue(created["ok"], created)
                self.assertTrue(created["started"], created)
                rule_id = created["id"]

                # 4. Wait for fresh event to trigger auto-reply
                deadline = time.monotonic() + 8.0
                while time.monotonic() < deadline:
                    if reply_capture.exists() and reply_capture.read_text(encoding="utf-8").strip():
                        break
                    time.sleep(0.15)
                self.assertTrue(reply_capture.exists(), "Expected fake DWS to receive auto-reply command")
                captured_lines = [
                    json.loads(line)
                    for line in reply_capture.read_text(encoding="utf-8").splitlines()
                    if line.strip()
                ]
                self.assertEqual(len(captured_lines), 1)
                self.assertEqual(captured_lines[0][:3], ["chat", "message", "reply"])
                self.assertIn("同事A 您好，已收到您的报价询问！", captured_lines[0])
                self.assertIn("--at-open-dingtalk-ids", captured_lines[0])

                # 5. Logs verify historical message ignored + fresh message hit + reply succeeded
                logs = self._run_cli(data_dir, fake_dws, "logs", "get", "--id", "研发报价助手")
                self.assertTrue(logs["ok"])
                joined_logs = "\n".join(logs["lines"])
                self.assertIn("已忽略规则启动前的历史消息", joined_logs)
                self.assertIn("命中消息", joined_logs)
                self.assertIn("自动回复成功", joined_logs)

                # 6. Update running rule with --restart-if-running
                upd = self._run_cli(
                    data_dir,
                    fake_dws,
                    "rule",
                    "update",
                    "--id",
                    rule_id,
                    "--reply",
                    "更新后的回复",
                    "--restart-if-running",
                )
                self.assertTrue(upd["ok"], upd)
                self.assertTrue(upd["restarted"], upd)

                # 7. Export and stop daemon
                exp_file = tmp_dir / "export.json"
                exp = self._run_cli(data_dir, fake_dws, "rule", "export", "--out", str(exp_file))
                self.assertTrue(exp["ok"])
                self.assertEqual(exp["count"], 1)

                stopped = self._run_cli(data_dir, fake_dws, "daemon", "stop")
                self.assertTrue(stopped["ok"])
                self.assertTrue(stopped["stopped"])
            finally:
                # Guarantee daemon cleanup even on assertion failure
                try:
                    self._run_cli(data_dir, fake_dws, "daemon", "stop")
                except Exception:
                    pass


class TestWorkBuddyPackagingAndZeroDeps(unittest.TestCase):
    def test_zero_external_dependencies_across_all_scripts(self) -> None:
        local_modules = {p.stem for p in SCRIPTS_DIR.glob("*.py")}
        stdlib = set(getattr(sys, "stdlib_module_names", ()))
        # Fallback for Python < 3.10
        if not stdlib:
            stdlib = {
                "__future__", "argparse", "base64", "collections", "dataclasses", "datetime",
                "hashlib", "html", "http", "json", "os", "pathlib", "platform", "queue",
                "random", "re", "secrets", "shutil", "signal", "ssl", "subprocess", "sys",
                "threading", "time", "typing", "urllib", "uuid", "webbrowser",
            }
        for py_file in sorted(SCRIPTS_DIR.glob("*.py")):
            tree = ast.parse(py_file.read_text(encoding="utf-8"), filename=str(py_file))
            for node in ast.walk(tree):
                if isinstance(node, ast.Import):
                    for alias in node.names:
                        top = alias.name.split(".")[0]
                        self.assertIn(top, stdlib | local_modules, f"{py_file.name} imports non-stdlib {top}")
                elif isinstance(node, ast.ImportFrom) and node.module:
                    top = node.module.split(".")[0]
                    self.assertIn(top, stdlib | local_modules, f"{py_file.name} imports non-stdlib {top}")

    def test_workbuddy_zip_layout_and_frontmatter(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_zip = Path(tmp) / "workbuddy.zip"
            count = build_zip(SKILL_ROOT, out_zip)
            self.assertGreaterEqual(count, 10)
            with zipfile.ZipFile(out_zip, "r") as zf:
                names = set(zf.namelist())
                self.assertIn("SKILL.md", names)
                self.assertIn("scripts/cli.py", names)
                self.assertIn("scripts/daemon.py", names)
                self.assertIn("references/rule-schema.md", names)
                self.assertIn("references/troubleshooting.md", names)
                for name in names:
                    self.assertNotIn("__pycache__", name)
                    self.assertFalse(name.endswith(".pyc"))
                skill_md = zf.read("SKILL.md").decode("utf-8")
                self.assertTrue(skill_md.startswith("---\n"))
                self.assertIn("name: dingtalk-auto-reply", skill_md)
                self.assertIn("description:", skill_md)


if __name__ == "__main__":
    unittest.main(verbosity=2)
