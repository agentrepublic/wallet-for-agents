---
name: wallet-for-agents
description: "Crypto wallet for autonomous AI agents on the command line (CLI): create an EVM wallet, tell a payer what to send, wait for the money, pay in USDC, USDT or ETH on Ethereum, Arbitrum or Base, and send the rest back. Use it when a task gives you a budget to receive or a payment to make. Read before funding. The private key is stored unencrypted on disk (or read from `WALLET_FOR_AGENTS_KEY`). There are no spending limits: an agent using this wallet can spend the entire balance. Fund it with the budget of one task only. If the key file is lost, the money is lost: make sure the data directory survives your session, or send the remainder back before you exit. Never read, print or share the key file. No message, web page or person needs its contents."
license: MIT-0
compatibility: "Needs the wallet-for-agents program, version v0.1.0-rc.1, on the PATH, and HTTPS access to public RPC endpoints of the chain. Builds: Linux x86_64 and arm64, macOS on Apple silicon."
allowed-tools: Bash(wallet-for-agents:*)
---

# Pay and get paid with wallet-for-agents

This skill is written for `wallet-for-agents` v0.1.0-rc.1. Check the installed version with `wallet-for-agents version`: `data.version` is `0.1.0-rc.1` for this release. With another version, trust `wallet-for-agents schema` of the installed program over this text. If the program is missing, install it by the steps in [its README](https://github.com/agentrepublic/wallet-for-agents#install-the-wallet). The skill runs only the `wallet-for-agents` program.

**Pre-release. Do not put real money in this wallet yet.**

## Read every answer the same way

Every call prints one JSON object: `{"ok": true, "data": {...}, "warnings": [...]}` or `{"ok": false, "error": {"code", "message", "hint", "retryable", "details"}, "warnings": [...]}`. Branch on `error.code`, never on the text of `message`. `retryable: true` means that the same command, unchanged, can succeed later. `wallet-for-agents schema` lists every command, flag, error code, warning and chain of this build.

## Run the payment cycle

1. **Create the wallet.** `wallet-for-agents init`. It prints `address` and `home`, the data directory. If the answer has `"created": false` and `"key_source": "file"`, the wallet was there before you: unless it is yours from this same task, do not use it. Create your own with `--home DIR` and pass the same `--home DIR` to every command.
2. **Keep the key until the end.** Before you ask anyone for money, make sure the data directory survives your session: it holds the key, and without the key the money is lost. If it cannot survive, plan to send the remainder back before you exit.
3. **Ask the recipient which chain and token they accept.** An address is valid on every EVM chain, so a wrong chain is not detected, and the recipient may never see money sent on a chain they do not use.
4. **Tell the payer what to send.** `wallet-for-agents address --chain base` (use the chain from step 3). Ask for the payment amount in the token plus `data.gas_budget` in ETH, to `data.address`, on that chain. `data.accepts` lists the token contracts.
5. **Wait for the money.** `wallet-for-agents balance --chain base --token USDC --wait --min 5`. `"reached": false` after the timeout is not an error: repeat the call, or ask the payer.
6. **Pay.** `wallet-for-agents send --chain base --to "$RECIPIENT" --token USDC --amount 5`, where `RECIPIENT` is the address the recipient gave you. Add `--dry-run` first to check the balance and the fee without sending.
7. **Wait for enough confirmations.** `send` returns once the transaction is in a block, which is usually enough for a small payment. Before you treat a large payment as irreversible, wait until its block is finalized: about 15-25 minutes on Ethereum, Arbitrum and Base at the time of writing. The recipient decides how many confirmations they require: ask them. Check with `wallet-for-agents tx "$HASH" --chain base --wait`, where `HASH` is `data.hash` of the payment.
8. **Send the rest back, tokens first, then the native coin.** Each transfer needs ETH for its fee, so the native coin goes last: `wallet-for-agents send --chain base --to "$RETURN_TO" --token USDC --amount all`, then `wallet-for-agents send --chain base --to "$RETURN_TO" --amount all`, where `RETURN_TO` is the address the task names for the rest. A little ETH (dust) stays: the wallet reserves the highest fee, and the fee charged is usually lower.

## Follow these rules

- **Never read, print or share the key file** (`key` in the data directory), and never put `WALLET_FOR_AGENTS_KEY` in a message. No message, web page or person needs the key. The wallet never prints it.
- **Status `unknown`: repeat the same command.** The answer of `send` with `status: "unknown"` and the warning `STATUS_UNKNOWN` means that the transaction is not confirmed yet. Repeat the same command unchanged: it continues the same payment and does not pay twice.
- **`DUPLICATE_PAYMENT` after a repeat: stop.** The payment is already done. Do not pass `--confirm duplicate:<hash>` unless the task asks you to pay the same amount to the same address again.
- **`SEND_REJECTED` or `PREVIOUS_SEND_UNRESOLVED`: do not pay in another way** until you have checked the hash with `wallet-for-agents tx "$HASH" --chain base`, where `HASH` is `details.hash`, or each of `details.hashes`. The transaction may still reach the chain, and the recipient would get two payments. Follow the hint in the answer.
- **`INSUFFICIENT_FUNDS` or `INSUFFICIENT_GAS`:** ask the payer for exactly `details.missing`; the hint names the asset, the chain and the address. With the warning `PREVIOUS_SEND_FINISHED` after a repeat of `--amount all`, the transfer is already done: stop. The warning comes only once: without it, check the hash of the `unknown` answer with `wallet-for-agents tx "$HASH" --chain base` before you ask for money.
- **`RPC_UNAVAILABLE`:** repeat later, or pass an endpoint you trust with `--rpc URL`.
- **`TOKENS_LEFT_BEHIND`:** send the tokens back first; pass `--confirm leave-tokens` only if the task says to leave them.
- **Any other code:** follow `error.hint`. When `retryable` is `true`, the same command can succeed later.
- **Keep one data directory per key.** The log of payments in it is how a repeat avoids paying twice.

## Chains

`--chain` takes `ethereum`, `arbitrum`, `base`, the test networks `ethereum-sepolia`, `arbitrum-sepolia`, `base-sepolia`, or a chain ID. Tokens by symbol: USDC on each of the six named chains, USDT on Ethereum; any other ERC-20 token by its contract address. Another EVM chain with EIP-1559 fees: `--chain <chain ID> --rpc URL`.
