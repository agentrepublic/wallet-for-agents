; An ERC-20 token for tests of send, written as bytecode by hand, with
; switches in its storage for the tokens that the wallet must handle.
;
; Storage: the balance of an address is the word at the slot equal to the
; address; slot 1 holds the mode, slot 2 the holdback, slot 3 an address.
; Any other function with selector S answers from slots S << 8 (the answer
; length in bytes, at most 128) and (S << 8) + 1 ... (S << 8) + 4, as in
; answering_contract.asm, so that decimals() and symbol() can be set.
;
; transfer(to, amount) reverts when the balance of the caller is below the
; amount. Otherwise it takes the amount from the caller and gives the
; recipient the amount minus the holdback; the holdback must not exceed
; the amount. Then, by the mode bits:
;   1: no Transfer event;
;   4: no event of its own; it calls emit(caller, to, received) of the
;      contract at the address in slot 3, which logs the Transfer instead;
;   2: it returns no value, as USDT on Ethereum does; otherwise true.
; Without mode bits it logs Transfer(caller, to, received) and returns true.
;
; emit(address from, address to, uint256 value), selector 0x00000001, logs
; Transfer(from, to, value) from this contract.
;
; Each line: the bytes of one instruction, then the instruction.
; Build test_token.hex from this file with:
;   sed -e 's/;.*//' test_token.asm | awk 'NF { printf "%s", $1 } END { print "" }'
;
6000        ; 0x000 PUSH1 0x00
35          ; 0x002 CALLDATALOAD      word 0 of the call data
60e0        ; 0x003 PUSH1 0xe0
1c          ; 0x005 SHR               selector S = word >> 224
80          ; 0x006 DUP1
63a9059cbb  ; 0x007 PUSH4 0xa9059cbb  transfer(address,uint256)
14          ; 0x00c EQ
61009b      ; 0x00d PUSH2 0x009b      -> transfer
57          ; 0x010 JUMPI
80          ; 0x011 DUP1
6370a08231  ; 0x012 PUSH4 0x70a08231  balanceOf(address)
14          ; 0x017 EQ
61005a      ; 0x018 PUSH2 0x005a      -> balance
57          ; 0x01b JUMPI
80          ; 0x01c DUP1
6300000001  ; 0x01d PUSH4 0x00000001  the emit function of this file
14          ; 0x022 EQ
610067      ; 0x023 PUSH2 0x0067      -> emit
57          ; 0x026 JUMPI
6008        ; 0x027 PUSH1 0x08
1b          ; 0x029 SHL               base = S << 8
80          ; 0x02a DUP1
54          ; 0x02b SLOAD             length L = storage[base]
80          ; 0x02c DUP1
15          ; 0x02d ISZERO
610055      ; 0x02e PUSH2 0x0055      -> no answer
57          ; 0x031 JUMPI
81          ; 0x032 DUP2
6001        ; 0x033 PUSH1 0x01
01          ; 0x035 ADD
54          ; 0x036 SLOAD
6000        ; 0x037 PUSH1 0x00
52          ; 0x039 MSTORE            memory[0..32] = storage[base + 1]
81          ; 0x03a DUP2
6002        ; 0x03b PUSH1 0x02
01          ; 0x03d ADD
54          ; 0x03e SLOAD
6020        ; 0x03f PUSH1 0x20
52          ; 0x041 MSTORE            memory[32..64] = storage[base + 2]
81          ; 0x042 DUP2
6003        ; 0x043 PUSH1 0x03
01          ; 0x045 ADD
54          ; 0x046 SLOAD
6040        ; 0x047 PUSH1 0x40
52          ; 0x049 MSTORE            memory[64..96] = storage[base + 3]
81          ; 0x04a DUP2
6004        ; 0x04b PUSH1 0x04
01          ; 0x04d ADD
54          ; 0x04e SLOAD
6060        ; 0x04f PUSH1 0x60
52          ; 0x051 MSTORE            memory[96..128] = storage[base + 4]
6000        ; 0x052 PUSH1 0x00
f3          ; 0x054 RETURN            return memory[0..L]
5b          ; 0x055 JUMPDEST          no answer, or a balance below the amount
6000        ; 0x056 PUSH1 0x00
80          ; 0x058 DUP1
fd          ; 0x059 REVERT            revert with no data
5b          ; 0x05a JUMPDEST          balance
6004        ; 0x05b PUSH1 0x04
35          ; 0x05d CALLDATALOAD      the address argument
54          ; 0x05e SLOAD
6000        ; 0x05f PUSH1 0x00
52          ; 0x061 MSTORE
6020        ; 0x062 PUSH1 0x20
6000        ; 0x064 PUSH1 0x00
f3          ; 0x066 RETURN            return memory[0..32]
5b          ; 0x067 JUMPDEST          emit(from, to, value): log Transfer
6044        ; 0x068 PUSH1 0x44
35          ; 0x06a CALLDATALOAD      value
6000        ; 0x06b PUSH1 0x00
52          ; 0x06d MSTORE            memory[0..32] = value
6024        ; 0x06e PUSH1 0x24
35          ; 0x070 CALLDATALOAD      topic 2: to
6004        ; 0x071 PUSH1 0x04
35          ; 0x073 CALLDATALOAD      topic 1: from
7fddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef ; 0x074 PUSH32 0xddf252ad... topic 0: Transfer(address,address,uint256)
6020        ; 0x095 PUSH1 0x20
6000        ; 0x097 PUSH1 0x00
a3          ; 0x099 LOG3              log memory[0..32]
00          ; 0x09a STOP
5b          ; 0x09b JUMPDEST          transfer(to, amount)
33          ; 0x09c CALLER
54          ; 0x09d SLOAD             balance of the caller
6024        ; 0x09e PUSH1 0x24
35          ; 0x0a0 CALLDATALOAD      amount
80          ; 0x0a1 DUP1
82          ; 0x0a2 DUP3
10          ; 0x0a3 LT                balance < amount
610055      ; 0x0a4 PUSH2 0x0055      -> revert
57          ; 0x0a7 JUMPI
80          ; 0x0a8 DUP1
82          ; 0x0a9 DUP3
03          ; 0x0aa SUB               balance - amount
33          ; 0x0ab CALLER
55          ; 0x0ac SSTORE            storage[caller] = balance - amount
6002        ; 0x0ad PUSH1 0x02
54          ; 0x0af SLOAD             holdback = storage[2]
90          ; 0x0b0 SWAP1
03          ; 0x0b1 SUB               received = amount - holdback
80          ; 0x0b2 DUP1
6004        ; 0x0b3 PUSH1 0x04
35          ; 0x0b5 CALLDATALOAD      to
54          ; 0x0b6 SLOAD
01          ; 0x0b7 ADD
6004        ; 0x0b8 PUSH1 0x04
35          ; 0x0ba CALLDATALOAD
55          ; 0x0bb SSTORE            storage[to] += received
6001        ; 0x0bc PUSH1 0x01
54          ; 0x0be SLOAD             mode = storage[1]
80          ; 0x0bf DUP1
6001        ; 0x0c0 PUSH1 0x01
16          ; 0x0c2 AND               mode 1: no event
61012b      ; 0x0c3 PUSH2 0x012b      -> done
57          ; 0x0c6 JUMPI
80          ; 0x0c7 DUP1
6004        ; 0x0c8 PUSH1 0x04
16          ; 0x0ca AND               mode 4: the event of another contract
610101      ; 0x0cb PUSH2 0x0101      -> foreign
57          ; 0x0ce JUMPI
81          ; 0x0cf DUP2
6000        ; 0x0d0 PUSH1 0x00
52          ; 0x0d2 MSTORE            memory[0..32] = received
6004        ; 0x0d3 PUSH1 0x04
35          ; 0x0d5 CALLDATALOAD      topic 2: to
33          ; 0x0d6 CALLER            topic 1: from
7fddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef ; 0x0d7 PUSH32 0xddf252ad... topic 0: Transfer(address,address,uint256)
6020        ; 0x0f8 PUSH1 0x20
6000        ; 0x0fa PUSH1 0x00
a3          ; 0x0fc LOG3              log memory[0..32]
61012b      ; 0x0fd PUSH2 0x012b      -> done
56          ; 0x100 JUMP
5b          ; 0x101 JUMPDEST          call emit(caller, to, received) of storage[3]
6300000001  ; 0x102 PUSH4 0x00000001
60e0        ; 0x107 PUSH1 0xe0
1b          ; 0x109 SHL
6000        ; 0x10a PUSH1 0x00
52          ; 0x10c MSTORE            memory[0..4] = the emit selector
33          ; 0x10d CALLER
6004        ; 0x10e PUSH1 0x04
52          ; 0x110 MSTORE            memory[4..36] = caller
6004        ; 0x111 PUSH1 0x04
35          ; 0x113 CALLDATALOAD
6024        ; 0x114 PUSH1 0x24
52          ; 0x116 MSTORE            memory[36..68] = to
81          ; 0x117 DUP2
6044        ; 0x118 PUSH1 0x44
52          ; 0x11a MSTORE            memory[68..100] = received
6000        ; 0x11b PUSH1 0x00        return size
6000        ; 0x11d PUSH1 0x00        return offset
6064        ; 0x11f PUSH1 0x64        argument size
6000        ; 0x121 PUSH1 0x00        argument offset
6000        ; 0x123 PUSH1 0x00        value
6003        ; 0x125 PUSH1 0x03
54          ; 0x127 SLOAD             address = storage[3]
5a          ; 0x128 GAS
f1          ; 0x129 CALL
50          ; 0x12a POP
5b          ; 0x12b JUMPDEST          done
6002        ; 0x12c PUSH1 0x02
16          ; 0x12e AND               mode 2: no return value
61013d      ; 0x12f PUSH2 0x013d      -> silent
57          ; 0x132 JUMPI
6001        ; 0x133 PUSH1 0x01
6000        ; 0x135 PUSH1 0x00
52          ; 0x137 MSTORE
6020        ; 0x138 PUSH1 0x20
6000        ; 0x13a PUSH1 0x00
f3          ; 0x13c RETURN            return true
5b          ; 0x13d JUMPDEST          silent
00          ; 0x13e STOP              return nothing
