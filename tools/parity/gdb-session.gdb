set pagination off
set confirm off
set height 0
set width 0
set remotetimeout 30
target remote localhost:@PORT@
info registers r0 r1 r3 pc msr cr lr ctr xer
p/x $SRR0
p/x $PVR
p/x $SVR
set $r3 = 0x12345678
p/x $r3
x/4wx 0x40000000
set {int}0x40000000 = 0xA5A55A5A
x/1wx 0x40000000
x/2wx 0x01000000
x/1wx 0xFFFC0004
x/4bx 0x40000001
stepi
p/x $pc
stepi
p/x $pc
monitor _reset
flushregs
p/x $pc
hbreak *0x01000010
info breakpoints
delete
monitor preserve1 0
monitor frob
detach
quit
