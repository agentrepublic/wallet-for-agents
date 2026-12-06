; A contract for tests that answers calls from its storage, so that one
; bytecode can play an ERC-20 token or the GasPriceOracle.
;
; balanceOf(address) returns the storage word at the slot equal to the
; address. Any other function with selector S returns the answer stored at
; slots S << 8 (the answer length in bytes, at most 128) and
; (S << 8) + 1 ... (S << 8) + 4 (the answer, 32 bytes per slot). A
; function without an answer, and a call without data, revert.
;
; Each line: the bytes of one instruction, then the instruction.
; Build answering_contract.hex from this file with:
;   sed -e 's/;.*//' answering_contract.asm | awk 'NF { printf "%s", $1 } END { print "" }'
;
6000        ; 0x00 PUSH1 0x00
35          ; 0x02 CALLDATALOAD           word 0 of the call data
60e0        ; 0x03 PUSH1 0xe0
1c          ; 0x05 SHR                    selector S = word >> 224
80          ; 0x06 DUP1
6370a08231  ; 0x07 PUSH4 0x70a08231      balanceOf(address)
14          ; 0x0c EQ
6042        ; 0x0d PUSH1 0x42             -> balance
57          ; 0x0f JUMPI
6008        ; 0x10 PUSH1 0x08
1b          ; 0x12 SHL                    base = S << 8
80          ; 0x13 DUP1
54          ; 0x14 SLOAD                  length L = storage[base]
80          ; 0x15 DUP1
15          ; 0x16 ISZERO
603d        ; 0x17 PUSH1 0x3d             -> no answer
57          ; 0x19 JUMPI
81          ; 0x1a DUP2
6001        ; 0x1b PUSH1 0x01
01          ; 0x1d ADD
54          ; 0x1e SLOAD
6000        ; 0x1f PUSH1 0x00
52          ; 0x21 MSTORE                 memory[0..32] = storage[base + 1]
81          ; 0x22 DUP2
6002        ; 0x23 PUSH1 0x02
01          ; 0x25 ADD
54          ; 0x26 SLOAD
6020        ; 0x27 PUSH1 0x20
52          ; 0x29 MSTORE                 memory[32..64] = storage[base + 2]
81          ; 0x2a DUP2
6003        ; 0x2b PUSH1 0x03
01          ; 0x2d ADD
54          ; 0x2e SLOAD
6040        ; 0x2f PUSH1 0x40
52          ; 0x31 MSTORE                 memory[64..96] = storage[base + 3]
81          ; 0x32 DUP2
6004        ; 0x33 PUSH1 0x04
01          ; 0x35 ADD
54          ; 0x36 SLOAD
6060        ; 0x37 PUSH1 0x60
52          ; 0x39 MSTORE                 memory[96..128] = storage[base + 4]
6000        ; 0x3a PUSH1 0x00
f3          ; 0x3c RETURN                 return memory[0..L]
5b          ; 0x3d JUMPDEST               no answer
6000        ; 0x3e PUSH1 0x00
80          ; 0x40 DUP1
fd          ; 0x41 REVERT                 revert with no data
5b          ; 0x42 JUMPDEST               balance
6004        ; 0x43 PUSH1 0x04
35          ; 0x45 CALLDATALOAD           the address argument
54          ; 0x46 SLOAD
6000        ; 0x47 PUSH1 0x00
52          ; 0x49 MSTORE
6020        ; 0x4a PUSH1 0x20
6000        ; 0x4c PUSH1 0x00
f3          ; 0x4e RETURN                 return memory[0..32]
