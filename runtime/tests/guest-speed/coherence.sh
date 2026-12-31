#!/bin/bash
# Run in the guest's bash from the workspace: bash coherence.sh LABEL — appends what the guest sees of
# coherence.txt (written by the app's file tools between calls) and the workspace mount line.
echo "$1 $(date +%T) [$(cat coherence.txt 2>/dev/null)] $(grep -o 'cache=[^,]*' /proc/mounts | head -1)" >> coherence.log
echo "  renew: $(cat /run/dsh-renew 2>/dev/null)" >> coherence.log
