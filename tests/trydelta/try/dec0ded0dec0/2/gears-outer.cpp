// Gears: a widget's drive train, which a later patch copies into its inner
// and outer halves and then removes.

int GearTeeth(int aRadius) { return aRadius * 6; }

int GearRatio(int aDriving, int aDriven) {
  if (aDriven == 0) {
    return 0;
  }
  return GearTeeth(aDriving) / GearTeeth(aDriven);
}

int MeshGears(int aFirst, int aSecond, int aThird) {
  int first = GearRatio(aFirst, aSecond);
  int second = GearRatio(aSecond, aThird);
  return first * second;
}

int SpinGear(int aSpeed, int aRatio) {
  int spun = aSpeed;
  for (int turn = 0; turn < aRatio; turn++) {
    spun += aSpeed / (turn + 1);
  }
  return spun;
}

int BrakeGear(int aSpeed) {
  while (aSpeed > 10) {
    aSpeed = aSpeed / 2;
  }
  return aSpeed;
}

int ShiftGears(int aSpeed, int aFrom, int aTo) {
  int ratio = MeshGears(aFrom, aTo, aFrom + aTo);
  int braked = BrakeGear(aSpeed);
  return SpinGear(braked, ratio);
}
